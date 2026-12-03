//! Stateless DLC contract lifecycle.
//!
//! This module completes a DLC using only wire messages, explicit party data,
//! and PSBTs. There is no contract manager, no persisted contract state, no
//! storage backend, and no blockchain client: every operation rebuilds and
//! validates what it needs from the [`OfferDlc`](ddk_messages::OfferDlc),
//! [`AcceptDlc`](ddk_messages::AcceptDlc), and [`SignDlc`](ddk_messages::SignDlc)
//! messages, which are the authoritative state.
//!
//! # Lifecycle
//!
//! ```text
//! offer party                                accept party
//! -----------                                ------------
//! create_offer ──────────── OfferDlc ──────► accept_offer ─┐
//!                                                          │ AcceptResult
//! ┌──────────────────────── AcceptDlc ◄─────────────────────┘
//! │ create_funding_psbt
//! │ sign own inputs (signing::*)
//! │ sign_accept ──────────── SignDlc ──────► create_funding_psbt
//! │                                          sign own inputs (signing::*)
//! │                                          finalize_sign ──► Transaction
//! │                                          broadcast via chain client
//! │
//! │ ... the oracles attest, or the refund locktime passes ...
//! │
//! └─ sign_cet / sign_refund ──► Transaction   sign_cet / sign_refund ──► Transaction
//!    broadcast via chain client               broadcast via chain client
//!
//!            anyone holding the three messages, with no key:
//!            settle_cet_from_messages ──► CetSettlement
//!            settle_refund_from_messages ──► Transaction
//! ```
//!
//! Either party can settle on its own, and neither needs the other's
//! cooperation to do it: the counterparty's half of the 2-of-2 spend was
//! committed in the messages it already sent. Since both parties' halves are in
//! the messages,
//! [`settle_cet_from_messages`](crate::contract::settle_cet_from_messages) and
//! [`settle_refund_from_messages`](crate::contract::settle_refund_from_messages)
//! settle with no key at all.
//!
//! Each party retains only the three wire messages, its DLC funding secret key,
//! and access to the keys of its funding inputs. Everything else — the funding
//! transaction, the CETs, the refund transaction, the contract id, the adaptor
//! information — is rebuilt from those messages whenever it is needed.
//!
//! The `SignDlc` matters to each side differently: the accepting party settles
//! with the signatures it carries, while for the offering party it only
//! confirms that the three messages describe one contract. Keyless settlement
//! uses the signatures of both the accept and the sign message.
//!
//! # PSBT as the signing boundary
//!
//! Funding inputs are regular wallet UTXOs, and wallets speak PSBT. The
//! funding PSBT built by [`create_funding_psbt`](crate::contract::create_funding_psbt) carries everything a signer
//! needs (`witness_utxo`, `non_witness_utxo`, redeem scripts, sighash type,
//! and the 2-of-2 `witness_script` of a splice input) and never contains
//! private key material. [`sign_accept`](crate::contract::sign_accept) and
//! [`finalize_sign`](crate::contract::finalize_sign) verify that a returned PSBT spends exactly the funding
//! transaction rebuilt from the messages — input count, outpoints, outputs,
//! locktime, and sequences — before extracting witnesses, so a signer cannot
//! mutate the transaction.
//!
//! Four funding sources produce those witnesses through the same lifecycle
//! (see [`signing`](crate::contract::signing)):
//!
//! | Source | How |
//! |--------|-----|
//! | DDK wallet | [`signing::sign_funding_psbt_with_wallet`](crate::contract::signing::sign_funding_psbt_with_wallet) with any [`ddk_manager::Wallet`] |
//! | Raw xpriv | [`signing::sign_funding_psbt_with_xpriv`](crate::contract::signing::sign_funding_psbt_with_xpriv) with per-input BIP32 paths |
//! | Private descriptor | [`signing::sign_funding_psbt_with_descriptor`](crate::contract::signing::sign_funding_psbt_with_descriptor) with per-input indexes |
//! | External / hardware signer | serialize the PSBT, sign and finalize externally, deserialize |
//!
//! # DLC funding keys versus wallet input keys
//!
//! Each party uses two kinds of keys. The *DLC funding key*
//! ([`PartyParams::funding_pubkey`](crate::contract::PartyParams::funding_pubkey) and the `funding_secret_key` arguments) is
//! a single secp256k1 key that controls the 2-of-2 funding output, the CET
//! adaptor signatures, and the refund signature. The *wallet input keys*
//! control the UTXOs spent into the funding transaction and never touch DLC
//! cryptography — they only sign the funding PSBT. A hardware wallet can hold
//! the input keys (PSBT exchange) while the application holds the DLC funding
//! key.
//!
//! # Keys outside the process
//!
//! The lifecycle functions above take the DLC funding key as an argument. A
//! vault, an HSM, a browser extension or a hardware signer that keeps it, and
//! the input keys, elsewhere drives the same lifecycle through
//! [`external`](crate::contract::external): each step is split into a request
//! saying exactly what to sign, as PSBTs and adaptor points, and a completion
//! that verifies what the signer returns before building the message. The
//! key-in-process functions are those same two halves with the signing done in
//! between, so both kinds of signer go through one code path.
//!
//! # Script support
//!
//! Built-in signers support native P2WPKH and P2SH-P2WPKH funding inputs;
//! descriptor signing supports `wpkh()` and `sh(wpkh())`, with or without a
//! wildcard. Unsupported script types fail with
//! [`ContractError::UnsupportedScriptType`](crate::contract::ContractError::UnsupportedScriptType) rather than producing incomplete
//! signatures.
//!
//! Every funding witness is verified before it goes into the funding
//! transaction, whoever produced it: the offering party checks its own when it
//! makes the sign message, the accepting party checks the offering party's
//! (see below) and its own when it finalizes. So an external signer can fund
//! either party's inputs only from coins whose witnesses DDK can verify:
//! native P2WPKH, P2SH-P2WPKH or Taproot key-path spends, signing with
//! `SIGHASH_ALL`. A witness for any other script type cannot be checked, so it
//! is refused with
//! [`ContractError::UnverifiableFundingWitness`](crate::contract::ContractError::UnverifiableFundingWitness)
//! rather than passed unverified. A witness longer than its input's declared
//! `max_witness_len` is refused with
//! [`ContractError::FundingWitnessTooLong`](crate::contract::ContractError::FundingWitnessTooLong):
//! the funding fee was paid on the declared length.
//!
//! # Verifying a signed contract
//!
//! [`verify_signed_contract`](crate::contract::verify_signed_contract) checks
//! that the three messages describe one contract and that every signature they
//! carry is valid: both parties' refund and CET adaptor signatures, the
//! offering party's funding witnesses, and its halves of any splice inputs. A
//! success means all of it was verified; it returns a
//! [`VerifiedContract`](crate::contract::VerifiedContract) holding the
//! contract id and the transactions.
//! [`finalize_sign`](crate::contract::finalize_sign) runs it before completing
//! the funding transaction; call it directly to check messages received or
//! restored from elsewhere.
//!
//! **The accepting party's funding witnesses are not in the three messages**,
//! so they are not part of what `verify_signed_contract` verifies, and no one
//! can verify them from the messages alone. The accepting party verifies and
//! adds them when it finalizes, and the funding transaction a
//! [`VerifiedContract`](crate::contract::VerifiedContract) exposes is unsigned.
//!
//! # Splicing
//!
//! A new contract can spend a previous contract's 2-of-2 funding output as an
//! input (a *splice*), which is how rollovers and collateral changes are
//! expressed. Only the offering party may contribute a splice input. Build it
//! from the previous contract's messages with
//! [`create_dlc_splice_input`](crate::contract::create_dlc_splice_input) and
//! place it in the offering party's funding inputs. Signing the prior 2-of-2
//! additionally requires each party's *previous-contract* funding secret key,
//! supplied to [`sign_accept_spliced`](crate::contract::sign_accept_spliced)
//! (offering party) and
//! [`finalize_sign_spliced`](crate::contract::finalize_sign_spliced) (accepting
//! party) as [`DlcInputSigningKey`](crate::contract::DlcInputSigningKey) values,
//! which [`ContractKeyProvider::dlc_input_signing_key`](crate::contract::ContractKeyProvider::dlc_input_signing_key)
//! recovers from the splice input alone. A signer that keeps that key
//! elsewhere leaves its half as a partial signature on the input in the
//! funding PSBT instead.
//!
//! # Settlement
//!
//! A funded contract ends in one of two transactions, both of which spend the
//! 2-of-2 funding output and are built entirely from the wire messages:
//!
//! | Outcome | With a funding key | Without a key |
//! |---------|--------------------|---------------|
//! | the oracles attest | [`sign_cet`](crate::contract::sign_cet) | [`settle_cet_from_messages`](crate::contract::settle_cet_from_messages) |
//! | nobody attests | [`sign_refund`](crate::contract::sign_refund) | [`settle_refund_from_messages`](crate::contract::settle_refund_from_messages) |
//!
//! Every party's half of either spend is already in the messages: its CET
//! adaptor signatures, which decrypt with the oracle signatures, and its refund
//! signature, both sent with the accept message (accepting party) or the sign
//! message (offering party). The two columns differ only in where the settling
//! party's half comes from.
//!
//! The key-based functions take the settling party's DLC funding secret key,
//! which signs this party's half and identifies which side is settling — so
//! the same call works for either party. The keyless functions take both halves
//! from the messages, so a watchtower, a server, or a party without its key can
//! settle. Both produce the same transaction, with the same txid.
//!
//! The CET functions additionally take the oracle attestations, each paired
//! with the index of its oracle in the contract's announcements. They select
//! the matching CET, verify the attestations against the announcements they
//! claim to come from, verify every signature taken from the messages, and
//! return the signed transaction;
//! [`settle_cet_from_messages`](crate::contract::settle_cet_from_messages) also
//! returns the CET's index, as a [`CetSettlement`](crate::contract::CetSettlement).
//!
//! Every outcome of an enum event is bound to the announcement's first nonce
//! (`oracle_nonces[0]`), as the DLC spec's single-nonce enum event requires. An
//! oracle that announces one nonce per outcome (Magnolia's convention) settles
//! the same way, as long as it attests with the first nonce; an attestation
//! signed with any other nonce is refused with
//! [`ContractError::InvalidAttestation`](crate::contract::ContractError::InvalidAttestation).
//!
//! ## What settlement verifies
//!
//! Settlement verifies what it needs to close, not the whole signed contract.
//! Every path rebuilds the contract from the messages and checks the sign
//! message's contract id. A CET path also checks the attestations against the
//! announcements, one party's full set of CET adaptor signatures (the
//! counterparty's for a key-based close, the accepting party's for a keyless
//! one) and every signature it puts on the witness. A refund path checks only
//! the refund signatures it combines. No path checks the funding witnesses,
//! and the refund paths check no CET adaptor signature or announcement, so a
//! contract can be refunded even when its oracle never produces a usable
//! attestation. A caller that wants the full check on the three messages
//! should run `verify_signed_contract` first.
//!
//! None of these functions enforces *when* a transaction may be broadcast.
//! CETs carry the offer's `cet_locktime` and the refund its `refund_locktime`;
//! the chain enforces those, and deciding which settlement path to take is the
//! caller's policy.
//!
//! Settling is the most expensive operation in the module: selecting a CET
//! means reconstructing the contract's adaptor information, which for a
//! large numeric contract is the same order of work as accepting it. That is
//! the cost of keeping no state.
//!
//! # Shaping the CETs with records on the offer
//!
//! A TLV record on the offer can change the CETs a contract produces; the
//! payout script override, which makes an enum outcome pay a third party in
//! the accepting party's place, is the first. Add the record to `offer.tlvs`
//! after [`create_offer`](crate::contract::create_offer) and before the offer
//! is sent. Every function here reads it from the offer from then on, and
//! [`validate_offer`](crate::contract::validate_offer) rejects one the
//! contract cannot carry. The records, and the path to adding one, are in
//! [`ddk_manager::contract::cet_records`].
//!
//! # Broadcasting and storage stay with the caller
//!
//! [`finalize_sign`](crate::contract::finalize_sign) returns a fully signed [`bitcoin::Transaction`];
//! broadcast it with the chain client of your choice (for example
//! [`ddk_manager::Blockchain::send_transaction`] implemented by
//! [`crate::chain::EsploraClient`]). Persisting messages for later execution
//! is likewise the caller's responsibility.
//!
//! Whether a contract is funded, confirmed, or closed is chain state, not
//! message state. [`tracker::ContractUtxoTracker`](crate::contract::tracker::ContractUtxoTracker)
//! follows each contract's 2-of-2 funding output over a `bdk_chain`
//! transaction graph, so a wallet built on this module learns confirmation
//! and the closing transaction from the chain.
//!
//! Lower-level operations (raw witnesses, adaptor signatures, contract ids)
//! live in [`advanced`](crate::contract::advanced).

pub mod advanced;
pub mod external;
pub mod signing;
pub mod tracker;

mod accept;
mod context;
mod create;
mod error;
mod finalize;
mod keys;
mod psbt;
mod settle;
mod sign;
mod splice;
mod types;
mod verify;

#[cfg(test)]
mod tests;

pub use accept::{accept_offer, create_dlc_transactions, create_signed_dlc_transactions};
pub use create::{create_offer, validate_offer};
pub use error::ContractError;
pub use finalize::{finalize_sign, finalize_sign_spliced};
pub use keys::{ContractKeyProvider, KeyScheme};
pub use psbt::create_funding_psbt;
pub use settle::{settle_cet_from_messages, settle_refund_from_messages, sign_cet, sign_refund};
pub use sign::{sign_accept, sign_accept_spliced};
pub use splice::{create_dlc_splice_input, DLC_INPUT_MAX_WITNESS_LEN};
pub use types::{
    chain_hash_from_network, funding_input, network_from_chain_hash, AcceptOfferParams,
    AcceptResult, CetSettlement, CreateOfferParams, DescriptorInput, DlcInputSigningKey,
    InputDerivation, Party, PartyParams, SignResult,
};
pub use verify::{verify_signed_contract, VerifiedContract};

/// The current DLC protocol version used by DDK.
pub const PROTOCOL_VERSION: u32 = 1;
