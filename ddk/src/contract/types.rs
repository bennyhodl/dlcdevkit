//! Parameter and result types for the stateless contract API.

use bitcoin::constants::ChainHash;
use bitcoin::key::rand::{thread_rng, Rng};
use bitcoin::psbt::Psbt;
use bitcoin::{Amount, Network, ScriptBuf, Transaction};
use ddk_dlc::secp256k1_zkp::{PublicKey, SecretKey};
use ddk_dlc::DlcTransactions;
use ddk_messages::contract_msgs::ContractInfo;
use ddk_messages::{AcceptDlc, FundingInput, SignDlc};

use super::error::ContractError;

/// Identifies which party's funding inputs an operation applies to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Party {
    /// The party that created the offer.
    Offer,
    /// The party that accepted the offer.
    Accept,
}

impl Party {
    /// The other side of the contract.
    pub(crate) fn counterparty(self) -> Party {
        match self {
            Party::Offer => Party::Accept,
            Party::Accept => Party::Offer,
        }
    }
}

/// One party's Bitcoin-level contract data.
///
/// The funding public key is the DLC funding key used for the multisig funding
/// output, adaptor signatures, and the refund signature. It is distinct from
/// the keys controlling `funding_inputs`, which are regular wallet UTXOs and
/// are signed through the PSBT signing layer.
#[derive(Clone, Debug)]
pub struct PartyParams {
    /// The DLC funding public key of this party.
    pub funding_pubkey: PublicKey,
    /// The wallet UTXOs this party contributes to the funding transaction.
    pub funding_inputs: Vec<FundingInput>,
    /// The script pubkey CET and refund payouts are sent to.
    pub payout_spk: ScriptBuf,
    /// Serial id ordering the payout output. Randomly generated when `None`.
    pub payout_serial_id: Option<u64>,
    /// The script pubkey funding change is sent to.
    pub change_spk: ScriptBuf,
    /// Serial id ordering the change output. Randomly generated when `None`.
    pub change_serial_id: Option<u64>,
}

/// Parameters for [`create_offer`](super::create_offer).
#[derive(Clone, Debug)]
pub struct CreateOfferParams {
    /// The chain the contract settles on. See [`chain_hash_from_network`].
    pub chain_hash: [u8; 32],
    /// Identifies the contract before it is funded. Randomly generated when `None`.
    pub temporary_contract_id: Option<[u8; 32]>,
    /// The contract payout and oracle information.
    pub contract_info: ContractInfo,
    /// The collateral contributed by the offering party.
    pub offer_collateral: Amount,
    /// The offering party's Bitcoin-level contract data.
    pub party: PartyParams,
    /// Serial id ordering the funding output. Randomly generated when `None`.
    pub fund_output_serial_id: Option<u64>,
    /// The fee rate, in satoshis per virtual byte, for the funding transaction and CETs.
    pub fee_rate_per_vb: u64,
    /// The earliest time CETs can be broadcast; must not be after the closest
    /// oracle event maturity. The time of creation when `None`, so the CETs
    /// settle the contract as soon as the oracles attest.
    pub cet_locktime: Option<u32>,
    /// The time after which the refund transaction can be broadcast.
    pub refund_locktime: u32,
    /// Contract feature flags. Use `0` unless a protocol extension requires otherwise.
    pub contract_flags: u8,
}

/// Parameters for [`accept_offer`](super::accept_offer).
#[derive(Clone, Debug)]
pub struct AcceptOfferParams {
    /// The accepting party's Bitcoin-level contract data.
    ///
    /// `party.funding_pubkey` must match the public key of the DLC funding
    /// secret key passed to [`accept_offer`](super::accept_offer).
    pub party: PartyParams,
    /// The minimum accepted interval between the oracle event maturity and the
    /// refund locktime.
    pub min_timeout_interval: u32,
    /// The maximum accepted interval between the oracle event maturity and the
    /// refund locktime.
    pub max_timeout_interval: u32,
    /// The accepting party's clock as a unix timestamp.
    ///
    /// An offer whose closest oracle event matured at or before this time is
    /// rejected, because the offering party may already know the outcome.
    pub now_unix: u64,
}

/// The result of [`accept_offer`](super::accept_offer).
///
/// This is an operation result, not persisted contract state. The accept
/// message is the authoritative artifact; the transactions and PSBT can be
/// deterministically rebuilt from the offer and accept messages at any time.
#[non_exhaustive]
pub struct AcceptResult {
    /// The accept message to send to the offering party.
    pub accept: AcceptDlc,
    /// The unsigned funding, CET, and refund transactions.
    pub transactions: DlcTransactions,
    /// The funding PSBT ready to be signed by either party's funding source.
    ///
    /// It carries whatever funding the accepting party's signer signed at
    /// accept (see [`external::AcceptRequest::funding`](super::external::AcceptRequest::funding)),
    /// verified (both wallet inputs and splice halves), so the accepting party
    /// can keep it and finalize from it.
    pub funding_psbt: Psbt,
    /// Serial ids of accept-side wallet inputs left unsigned in the funding
    /// PSBT at accept time.
    pub(crate) missing_wallet_inputs: Vec<u64>,
    /// Serial ids of offer splice inputs whose accept-side half was not present
    /// in the funding PSBT at accept time.
    pub(crate) missing_splice_inputs: Vec<u64>,
}

impl AcceptResult {
    /// Serial ids of accept-side wallet inputs that still need to be signed
    /// before finalization, in funding-transaction input order.
    ///
    /// Empty when the accepting party contributes no wallet inputs or the
    /// signer signed every accept-side wallet input at accept time.
    pub fn missing_wallet_inputs(&self) -> &[u64] {
        &self.missing_wallet_inputs
    }

    /// Serial ids of splice inputs that still need the accepting party's half
    /// signature before finalization, in funding-transaction input order.
    ///
    /// Empty when the contract has no splice inputs or the signer signed every
    /// splice half at accept time.
    pub fn missing_splice_inputs(&self) -> &[u64] {
        &self.missing_splice_inputs
    }

    /// Returns `true` when every splice input in the offer has a verified
    /// accept-side half signature in [`funding_psbt`](Self::funding_psbt)
    /// (always `true` for non-splice contracts).
    pub fn all_splice_inputs_signed(&self) -> bool {
        self.missing_splice_inputs.is_empty()
    }

    /// Returns `true` when every accept-side wallet input and every splice
    /// half has a verified signature in [`funding_psbt`](Self::funding_psbt),
    /// so [`funding_psbt`](Self::funding_psbt) can finalize the contract
    /// without asking the signer again.
    pub fn all_funding_signed(&self) -> bool {
        self.missing_wallet_inputs.is_empty() && self.missing_splice_inputs.is_empty()
    }
}

/// The result of [`sign_accept`](super::sign_accept).
#[non_exhaustive]
pub struct SignResult {
    /// The sign message to send to the accepting party.
    pub sign: SignDlc,
    /// The unsigned funding, CET, and refund transactions.
    pub transactions: DlcTransactions,
}

/// The result of
/// [`settle_cet_from_messages`](super::settle_cet_from_messages).
#[derive(Clone, Debug)]
pub struct CetSettlement {
    /// The CET with both halves of the 2-of-2 funding spend on its witness,
    /// ready to broadcast.
    pub transaction: Transaction,
    /// The CET's position in the contract's CETs, as in the
    /// [`DlcTransactions::cets`] that
    /// [`create_signed_dlc_transactions`](super::create_signed_dlc_transactions)
    /// rebuilds. For a contract with several disjoint contract infos the CETs
    /// of each follow those of the one before.
    pub cet_index: usize,
}

/// Identifies a funding input and the BIP32 path that derives its key.
///
/// Inputs are identified by their funding input serial id, not by transaction
/// position, so derivations remain stable regardless of input ordering.
#[derive(Clone, Debug)]
pub struct InputDerivation {
    /// The serial id of the funding input to sign.
    pub input_serial_id: u64,
    /// The derivation path of the key controlling the input, relative to the
    /// extended private key passed to
    /// [`sign_funding_psbt_with_xpriv`](super::signing::sign_funding_psbt_with_xpriv).
    pub derivation_path: bitcoin::bip32::DerivationPath,
}

/// Identifies a funding input and the descriptor derivation index for its script.
#[derive(Clone, Debug)]
pub struct DescriptorInput {
    /// The serial id of the funding input to sign.
    pub input_serial_id: u64,
    /// The wildcard derivation index of the input's script. Ignored for
    /// descriptors without a wildcard.
    pub derivation_index: u32,
}

/// A previous-contract DLC funding secret key used to sign a splice input.
///
/// Splicing spends the 2-of-2 funding output of a previous contract, which
/// requires that contract's DLC funding secret key — distinct from the new
/// contract's funding key. Each key is matched to its DLC funding input by
/// serial id.
#[derive(Clone, Debug)]
pub struct DlcInputSigningKey {
    /// The serial id of the DLC (splice) funding input this key signs.
    pub input_serial_id: u64,
    /// The funding secret key of the previous contract whose 2-of-2 funding
    /// output is being spliced into the new contract.
    pub prior_funding_secret_key: SecretKey,
}

/// Creates a funding input from a previous transaction and output index.
///
/// A random serial id is generated when `input_serial_id` is `None`. For
/// P2SH-wrapped SegWit inputs, `redeem_script` must contain the witness
/// program; for native SegWit inputs it must be empty. For P2WPKH inputs,
/// use `108` (`ddk_dlc::P2WPKH_WITNESS_SIZE`) for `max_witness_len` so signers
/// that do not grind low-R ECDSA signatures never exceed the declared bound.
pub fn funding_input(
    previous_transaction: &Transaction,
    vout: u32,
    input_serial_id: Option<u64>,
    sequence: u32,
    max_witness_len: u16,
    redeem_script: ScriptBuf,
) -> Result<FundingInput, ContractError> {
    let prevout = previous_transaction
        .output
        .get(vout as usize)
        .ok_or_else(|| {
            ContractError::InvalidFundingInput(format!("previous output {vout} does not exist"))
        })?;
    if prevout.script_pubkey.is_p2sh() {
        if redeem_script.is_empty() {
            return Err(ContractError::InvalidFundingInput(
                "P2SH input requires a redeem script".to_string(),
            ));
        }
        if ScriptBuf::new_p2sh(&redeem_script.script_hash()) != prevout.script_pubkey {
            return Err(ContractError::InvalidFundingInput(
                "redeem script does not match the P2SH script pubkey".to_string(),
            ));
        }
    } else if !redeem_script.is_empty() {
        return Err(ContractError::InvalidFundingInput(
            "redeem script provided for a non-P2SH input".to_string(),
        ));
    }
    Ok(FundingInput {
        input_serial_id: input_serial_id.unwrap_or_else(random_serial_id),
        prev_tx: bitcoin::consensus::serialize(previous_transaction),
        prev_tx_vout: vout,
        sequence,
        max_witness_len,
        redeem_script,
        dlc_input: None,
    })
}

/// Returns the DLC chain hash for a network, suitable for
/// [`CreateOfferParams::chain_hash`].
pub fn chain_hash_from_network(network: Network) -> [u8; 32] {
    ddk_manager::contract::chain_hash_from_network(network)
}

/// Returns the network an offer's `chain_hash` names, the inverse of
/// [`chain_hash_from_network`], or `None` for a chain no [`Network`] is.
///
/// A signer checks it before signing, so that keys for one network never sign
/// a contract on another.
pub fn network_from_chain_hash(chain_hash: [u8; 32]) -> Option<Network> {
    Network::from_chain_hash(ChainHash::from(chain_hash))
}

pub(crate) fn random_serial_id() -> u64 {
    thread_rng().gen()
}

pub(crate) fn random_temporary_contract_id() -> [u8; 32] {
    let mut id = [0u8; 32];
    thread_rng().fill(&mut id);
    id
}
