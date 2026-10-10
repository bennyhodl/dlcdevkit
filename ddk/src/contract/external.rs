//! Contract signing by a signer outside this process.
//!
//! [`accept_offer`](super::accept_offer), [`sign_accept_spliced`](super::sign_accept_spliced)
//! and [`finalize_sign_spliced`](super::finalize_sign_spliced) take a party's
//! DLC funding keys in the process. A vault, an HSM, a browser extension or a
//! hardware wallet keeps them somewhere else. This module splits each of those
//! steps around the signer: a *request* says exactly what to sign, the signer
//! answers it, and *completion* verifies the answer and builds the result. The
//! key-in-process functions are the same two halves with a signer in the
//! process between them, so there is one code path whoever holds the keys.
//!
//! | Step | Request | The signer answers with | Completion | Result |
//! |------|---------|-------------------------|------------|--------|
//! | accept an offer | [`accept_request`] | [`ContractSignatures`] and the funding PSBT | [`complete_accept`] | [`AcceptResult`] |
//! | sign the accept | [`sign_request`] | [`ContractSignatures`] and the signed funding PSBT | [`complete_sign`] | [`SignResult`] |
//! | finalize the funding | [`finalize_request`] | the signed funding PSBT | [`complete_finalize`] | the funding transaction |
//!
//! [`accept_request`] validates the offer's protocol structure (leaving
//! timeout policy, clock checks, and oracle announcement validation to the
//! caller or [`validate_offer`](super::validate_offer)), while
//! [`sign_request`] and [`finalize_request`] verify the counterparty's
//! signatures first so a signer is only asked to sign once the counterparty
//! has committed. [`finalize_request`] verifies the three messages with
//! [`verify_signed_contract`], so a contract signed under an earlier fee rule
//! finalizes too.
//!
//! # What gets signed
//!
//! The *contract funding key* signs the refund transaction and one adaptor
//! signature per CET outcome ([`ContractSigningRequest`]). Each is a PSBT
//! spending the 2-of-2 funding output, so the signer computes its sighash the
//! way it would for any PSBT; an adaptor signature is then encrypted to its
//! adaptor point instead of being a plain signature. A PSBT-speaking signer
//! can return a signed refund PSBT through
//! [`ContractSignatures::from_refund_psbt`], or pass a raw
//! [`bitcoin::ecdsa::Signature`] through [`ContractSignatures::new`].
//!
//! The funding inputs are signed in the funding PSBT ([`FundingSigningRequest`]).
//! A signer may act as a BIP-174 Finalizer (`final_script_witness`) or a
//! BIP-174 Signer (`partial_sigs` for P2WPKH and P2SH-P2WPKH, `tap_key_sig`
//! for Taproot key-path spends); stripped hardware PSBTs that omit
//! `witness_utxo` and `non_witness_utxo` on the way back are accepted because
//! completion reads the spent scripts from the contract messages. A splice
//! input spends the previous contract's 2-of-2, of which each party holds one
//! key: the signer leaves its half as a partial signature (`partial_sigs`),
//! and the two halves are combined when the funding transaction is finalized.
//!
//! The funding transaction is fixed once the offer and the accepting party's
//! parameters are, so [`AcceptRequest::funding`] already asks for the
//! accepting party's funding. A signer that signs in one batch, such as an
//! HSM, signs its wallet inputs and splice halves there with the refund and
//! the CETs; [`complete_accept`] verifies every wallet input and splice half
//! present in the PSBT, reports any still-unsigned inputs through
//! [`AcceptResult::missing_wallet_inputs`] /
//! [`AcceptResult::missing_splice_inputs`] /
//! [`AcceptResult::all_funding_signed`] /
//! [`AcceptResult::all_splice_inputs_signed`], and returns the PSBT in
//! [`AcceptResult::funding_psbt`], which completes the funding transaction
//! without asking the signer again. Any funding input left out at accept is
//! signed at finalize instead.
//!
//! # Nothing the signer returns is trusted
//!
//! Completion rejects a funding PSBT whose unsigned transaction differs from
//! the one requested, a signature by any key but the requested one, a sighash
//! other than `SIGHASH_ALL`, and a number of adaptor signatures other than the
//! number requested. It verifies the refund signature, every CET adaptor
//! signature, every splice signature and every wallet input witness (see
//! [`ddk_dlc::verify_funding_witness`]) before it builds anything from them. A
//! wallet input witness for a script type that cannot be verified is refused
//! with [`ContractError::UnverifiableFundingWitness`], and one longer than the
//! input's declared `max_witness_len` with
//! [`ContractError::FundingWitnessTooLong`].
//!
//! A request can only be made by its request function, and completion trusts
//! what it carries: the transactions and adaptor points the signer was asked
//! about are not rebuilt a second time. Keep the request between the two
//! halves, or make it again from the same messages.

use bitcoin::psbt::Psbt;
use bitcoin::secp256k1::Message;
use bitcoin::sighash::{EcdsaSighashType, SighashCache};
use bitcoin::{Amount, Transaction, TxOut};
use ddk_dlc::secp256k1_zkp::ecdsa::Signature;
use ddk_dlc::secp256k1_zkp::{All, EcdsaAdaptorSignature, PublicKey, Secp256k1, SecretKey};
use ddk_dlc::DlcTransactions;
use ddk_messages::{
    AcceptDlc, CetAdaptorSignatures, DlcInput, FundingInput, FundingSignatures, OfferDlc, SignDlc,
};

use super::context::{
    apply_funding_signatures, build_context, cet_adaptor_points, context_from_messages,
    contract_id_from_transactions, dlc_party_params, ensure_funding_key, ensure_no_dlc_inputs,
    ensure_unique_input_serial_ids, funding_input_index, funding_input_position,
    funding_prevouts_from_inputs, previous_output, splice_half, verify_contract_signatures,
    verify_funding_signatures, verify_wallet_funding_witness,
};
use super::create::{resolve_change_serial_id, validate_offer_terms};
use super::error::ContractError;
use super::psbt::{
    apply_verified_wallet_witness, build_funding_psbt, ensure_psbt_matches_funding_transaction,
    extract_funding_signatures, extract_wallet_witness, has_wallet_signature,
    required_splice_signature, splice_signature,
};
use super::splice::prior_temporary_contract_id;
use super::types::{
    random_serial_id, AcceptResult, DlcInputSigningKey, Party, PartyParams, SignResult,
};
use super::verify::verify_signed_contract;

/// What the contract funding key signs: the refund transaction, and one CET
/// adaptor signature per entry of `adaptor_points`.
///
/// Every PSBT spends the contract's 2-of-2 funding output and carries, on its
/// one input, the funding output as `witness_utxo`, the 2-of-2 as
/// `witness_script`, and `SIGHASH_ALL`.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ContractSigningRequest {
    /// The contract funding key that must sign everything here.
    pub funding_pubkey: PublicKey,
    /// The refund transaction.
    pub refund: Psbt,
    /// Every CET, by CET index.
    pub cets: Vec<Psbt>,
    /// One entry per adaptor signature, in signature order: the index into
    /// `cets` of the CET it signs and the adaptor point it is encrypted to. A
    /// CET appears once per oracle outcome combination that settles to it.
    ///
    /// For enumerated events, each outcome is encrypted against the oracle's
    /// first announcement nonce (`oracle_nonces[0]`), matching
    /// [`sign_cet`](super::sign_cet), even if the announcement lists extra
    /// nonces.
    pub adaptor_points: Vec<(usize, PublicKey)>,
}

/// A signer's answer to a [`ContractSigningRequest`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ContractSignatures {
    /// The signature of the refund transaction, with its sighash type, which
    /// must be `SIGHASH_ALL`.
    pub refund_signature: bitcoin::ecdsa::Signature,
    /// One adaptor signature per entry of the request's `adaptor_points`, in
    /// the same order.
    pub cet_adaptor_signatures: Vec<EcdsaAdaptorSignature>,
}

impl ContractSignatures {
    /// Builds a contract signature answer from a refund signature and CET
    /// adaptor signatures.
    pub fn new(
        refund_signature: bitcoin::ecdsa::Signature,
        cet_adaptor_signatures: Vec<EcdsaAdaptorSignature>,
    ) -> Self {
        Self {
            refund_signature,
            cet_adaptor_signatures,
        }
    }

    /// Builds a contract signature answer from a signed refund PSBT and CET
    /// adaptor signatures.
    ///
    /// `signed_refund_psbt` must spend the same unsigned transaction as
    /// `request.refund` and carry a `SIGHASH_ALL` signature by
    /// `request.funding_pubkey`, either as a `partial_sigs` entry (a BIP-174
    /// Signer, including a stripped PSBT with UTXO metadata omitted) or inside
    /// a finalized 2-of-2 witness (`[empty, sig, sig, witness_script]`).
    pub fn from_refund_psbt(
        request: &ContractSigningRequest,
        signed_refund_psbt: &Psbt,
        cet_adaptor_signatures: Vec<EcdsaAdaptorSignature>,
    ) -> Result<Self, ContractError> {
        if signed_refund_psbt.unsigned_tx != request.refund.unsigned_tx
            || signed_refund_psbt.inputs.len() != 1
        {
            return Err(ContractError::PsbtMismatch(
                "signed refund PSBT does not match the requested refund transaction".to_string(),
            ));
        }

        let input = &signed_refund_psbt.inputs[0];
        let key = bitcoin::PublicKey::new(request.funding_pubkey);
        let refund_signature = if let Some(&signature) = input.partial_sigs.get(&key) {
            if signature.sighash_type != EcdsaSighashType::All {
                return Err(ContractError::InvalidSignature(format!(
                    "the refund is signed with {}, SIGHASH_ALL is required",
                    signature.sighash_type
                )));
            }
            signature
        } else if let Some(witness) = input
            .final_script_witness
            .as_ref()
            .filter(|witness| witness.len() == 4 && witness.nth(0) == Some(&[]))
        {
            let expected_script = request.refund.inputs[0]
                .witness_script
                .as_ref()
                .map(|script| script.as_bytes());
            if witness.nth(3) != expected_script {
                return Err(ContractError::InvalidSignature(
                    "finalized refund witness script does not match the 2-of-2 funding script"
                        .to_string(),
                ));
            }
            let (sighash, _) = psbt_sighash(&request.refund, 0)?;
            let secp = Secp256k1::verification_only();
            [1, 2]
                .into_iter()
                .filter_map(|index| witness.nth(index))
                .filter_map(|bytes| bitcoin::ecdsa::Signature::from_slice(bytes).ok())
                .find(|candidate| {
                    candidate.sighash_type == EcdsaSighashType::All
                        && secp
                            .verify_ecdsa(&sighash, &candidate.signature, &request.funding_pubkey)
                            .is_ok()
                })
                .ok_or_else(|| {
                    ContractError::InvalidSignature(format!(
                        "refund PSBT finalized witness has no valid SIGHASH_ALL signature by {}",
                        request.funding_pubkey
                    ))
                })?
        } else {
            return Err(ContractError::InvalidSignature(format!(
                "refund PSBT has no signature by {}",
                request.funding_pubkey
            )));
        };

        Ok(Self::new(refund_signature, cet_adaptor_signatures))
    }
}

/// The funding PSBT, and the wallet and splice inputs of it this party signs.
///
/// The signer returns the PSBT with this party's wallet inputs either
/// finalized (`final_script_witness`) or partially signed (`partial_sigs` for
/// P2WPKH / P2SH-P2WPKH, `tap_key_sig` for Taproot key-path), and a
/// `SIGHASH_ALL` partial signature by each `splice_inputs` entry's key on that
/// input. Stripped PSBTs that omit `witness_utxo` and `non_witness_utxo` on
/// the returned PSBT are accepted. Inputs of the counterparty stay as they are.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct FundingSigningRequest {
    /// The funding PSBT, as [`create_funding_psbt`](super::create_funding_psbt)
    /// builds it.
    pub psbt: Psbt,
    /// This party's ordinary (non-splice) wallet inputs, in funding-transaction
    /// input order.
    pub wallet_inputs: Vec<WalletInputToSign>,
    /// This party's half of each splice input, in funding-transaction input
    /// order.
    pub splice_inputs: Vec<SpliceInputToSign>,
}

/// An ordinary (non-splice) wallet input this party signs in the funding PSBT.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct WalletInputToSign {
    /// The serial id of the wallet input.
    pub input_serial_id: u64,
    /// The index of the input in the funding transaction and the funding PSBT.
    pub input_index: usize,
    /// The previous output spent by this input.
    pub prevout: TxOut,
}

/// A splice input this party signs one half of, with its funding key of the
/// previous contract.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpliceInputToSign {
    /// The serial id of the splice input.
    pub input_serial_id: u64,
    /// The index of the input in the funding transaction and the funding PSBT.
    pub input_index: usize,
    /// The key that signs: this party's funding key in the previous contract.
    pub funding_pubkey: PublicKey,
    /// The previous contract's temporary id, from which a signer that derives
    /// a key per contract, such as
    /// [`ContractKeyProvider`](super::ContractKeyProvider), derives
    /// `funding_pubkey`'s secret key.
    pub temporary_contract_id: [u8; 32],
}

/// What the accepting party signs to accept an offer. Made by
/// [`accept_request`], completed by [`complete_accept`].
pub struct AcceptRequest {
    contract: ContractSigningRequest,
    funding: FundingSigningRequest,
    offer: OfferDlc,
    party: PartyParams,
    payout_serial_id: u64,
    change_serial_id: u64,
    accept_collateral: Amount,
    transactions: DlcTransactions,
}

impl std::fmt::Debug for AcceptRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcceptRequest")
            .field("contract", &self.contract)
            .field("funding", &self.funding)
            .field("payout_serial_id", &self.payout_serial_id)
            .field("change_serial_id", &self.change_serial_id)
            .field("accept_collateral", &self.accept_collateral)
            .finish_non_exhaustive()
    }
}

impl AcceptRequest {
    /// The refund and CETs the accepting party's contract funding key signs.
    pub fn contract(&self) -> &ContractSigningRequest {
        &self.contract
    }

    /// The accepting party's funding inputs: its wallet inputs and its half of
    /// each splice input.
    ///
    /// The signer may sign any of it now, in the same batch as
    /// [`contract`](Self::contract), or leave it for
    /// [`finalize_request`]. What it signs now comes back through
    /// [`complete_accept`] in [`AcceptResult::funding_psbt`].
    pub fn funding(&self) -> &FundingSigningRequest {
        &self.funding
    }

    /// The payout serial id, as given in the parameters or drawn by
    /// [`accept_request`].
    pub fn payout_serial_id(&self) -> u64 {
        self.payout_serial_id
    }

    /// The change serial id, as given in the parameters or drawn by
    /// [`accept_request`].
    pub fn change_serial_id(&self) -> u64 {
        self.change_serial_id
    }
}

/// What the offering party signs to answer an accept message: the refund and
/// the CETs, and its funding inputs. Made by [`sign_request`], completed by
/// [`complete_sign`].
pub struct SignRequest {
    contract: ContractSigningRequest,
    funding: FundingSigningRequest,
    offer: OfferDlc,
    accept: AcceptDlc,
    transactions: DlcTransactions,
}

impl std::fmt::Debug for SignRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignRequest")
            .field("contract", &self.contract)
            .field("funding", &self.funding)
            .finish_non_exhaustive()
    }
}

impl SignRequest {
    /// The refund and CETs the offering party's contract funding key signs.
    pub fn contract(&self) -> &ContractSigningRequest {
        &self.contract
    }

    /// The offering party's funding inputs: its wallet inputs and its half of
    /// each splice input.
    pub fn funding(&self) -> &FundingSigningRequest {
        &self.funding
    }
}

/// What the accepting party signs to complete the funding transaction once the
/// sign message is verified. Made by [`finalize_request`], completed by
/// [`complete_finalize`].
#[derive(Debug)]
pub struct FinalizeRequest {
    funding: FundingSigningRequest,
    offer: OfferDlc,
    accept: AcceptDlc,
    sign: SignDlc,
    funding_transaction: Transaction,
}

impl FinalizeRequest {
    /// The accepting party's funding inputs: its wallet inputs and its half of
    /// each splice input.
    pub fn funding(&self) -> &FundingSigningRequest {
        &self.funding
    }
}

/// Validates an offer's structure and says what the accepting party signs to
/// accept it.
///
/// Validates the offer's protocol structure and CET records without applying a
/// timeout policy, clock check, or oracle announcement validation. Call
/// [`validate_offer`](super::validate_offer) beforehand if you want DDK's
/// timeout, clock, and standard announcement checks; leaving announcement
/// validation to the caller also allows non-standard oracle conventions (such
/// as announcements carrying extra nonces on an enum event) that the caller
/// validates itself. Note that for enumerated events, DDK always binds every
/// outcome's CET adaptor point to the oracle's first nonce
/// (`oracle_nonces[0]`, matching [`sign_cet`](super::sign_cet)), so
/// settlement requires an attestation signed with `oracle_nonces[0]`.
///
/// `party.funding_pubkey` is the key the signer must sign with. Serial ids
/// omitted from `party` are drawn here and reported by
/// [`AcceptRequest::payout_serial_id`] and [`AcceptRequest::change_serial_id`]:
/// set them in `party` and the request made again is the same request, so a
/// signer that crashed between request and completion can be asked again.
pub fn accept_request(
    offer: &OfferDlc,
    party: PartyParams,
) -> Result<AcceptRequest, ContractError> {
    validate_offer_terms(offer)?;
    ensure_no_dlc_inputs(&party.funding_inputs)?;
    ensure_unique_input_serial_ids(offer, &party.funding_inputs)?;
    let accept_collateral = offer
        .get_total_collateral()
        .checked_sub(offer.offer_collateral)
        .ok_or_else(|| {
            ContractError::InvalidOffer("offer collateral exceeds total collateral".to_string())
        })?;

    let payout_serial_id = party.payout_serial_id.unwrap_or_else(random_serial_id);
    let change_serial_id = resolve_change_serial_id(
        party.change_serial_id,
        offer.fund_output_serial_id,
        ContractError::InvalidAccept,
    )?;
    let accept_params = dlc_party_params(
        party.funding_pubkey,
        party.payout_spk.clone(),
        payout_serial_id,
        party.change_spk.clone(),
        change_serial_id,
        accept_collateral,
        &party.funding_inputs,
    )?;
    let context = build_context(offer, &accept_params)?;
    let adaptor_points =
        cet_adaptor_points(&context.execution_infos, offer.get_total_collateral())?;
    Ok(AcceptRequest {
        contract: ContractSigningRequest::new(
            &context.transactions,
            adaptor_points,
            party.funding_pubkey,
        )?,
        funding: FundingSigningRequest::new(
            offer,
            &party.funding_inputs,
            &context.transactions.fund,
            Party::Accept,
        )?,
        offer: offer.clone(),
        party,
        payout_serial_id,
        change_serial_id,
        accept_collateral,
        transactions: context.transactions,
    })
}

/// Verifies the accepting party's signatures and builds the accept message.
///
/// `signed_funding_psbt` is the request's funding PSBT as the signer returned
/// it (see [`AcceptRequest::funding`]). Every accept-side wallet input and
/// splice half carrying signature data is verified here; any input left
/// unsigned is reported in [`AcceptResult::missing_wallet_inputs`] and
/// [`AcceptResult::missing_splice_inputs`] so an HSM or single-batch signer
/// can require [`AcceptResult::all_funding_signed`] (or
/// [`AcceptResult::all_splice_inputs_signed`]) right away, while a two-step
/// signer can defer funding signing to [`finalize_request`]. A signer that
/// signs no funding yet passes the request's PSBT as it is. Verified wallet
/// witnesses and splice halves are merged onto the request's full funding PSBT
/// in [`AcceptResult::funding_psbt`], so UTXO metadata is preserved even when
/// the signer returned a stripped PSBT.
pub fn complete_accept(
    request: AcceptRequest,
    signatures: ContractSignatures,
    signed_funding_psbt: &Psbt,
) -> Result<AcceptResult, ContractError> {
    let AcceptRequest {
        contract,
        funding,
        offer,
        party,
        payout_serial_id,
        change_serial_id,
        accept_collateral,
        transactions,
    } = request;
    let refund_signature = contract.verify(&transactions, &signatures)?;
    ensure_psbt_matches_funding_transaction(signed_funding_psbt, &transactions.fund)?;
    let secp = Secp256k1::new();
    let mut funding_psbt = funding.psbt;
    let mut missing_wallet_inputs = Vec::new();
    if !funding.wallet_inputs.is_empty() {
        let prevouts = funding_prevouts_from_inputs(&offer, &party.funding_inputs)?;
        for wallet in &funding.wallet_inputs {
            let input = party
                .funding_inputs
                .iter()
                .find(|input| input.input_serial_id == wallet.input_serial_id)
                .ok_or_else(|| {
                    ContractError::InvalidFundingInput(format!(
                        "wallet input serial id {} was not found in the accept inputs",
                        wallet.input_serial_id
                    ))
                })?;
            let input_index = wallet.input_index;
            let psbt_input = &signed_funding_psbt.inputs[input_index];
            if has_wallet_signature(psbt_input) {
                let witness = extract_wallet_witness(input, psbt_input, input_index)?;
                verify_wallet_funding_witness(
                    &secp,
                    &transactions.fund,
                    input_index,
                    input,
                    &prevouts,
                    &witness,
                    ContractError::InvalidSignature,
                )?;
                apply_verified_wallet_witness(
                    input,
                    &mut funding_psbt.inputs[input_index],
                    witness,
                    input_index,
                )?;
            } else {
                missing_wallet_inputs.push(wallet.input_serial_id);
            }
        }
    }
    let mut missing_splice_inputs = Vec::new();
    for splice in &funding.splice_inputs {
        let input = offer
            .funding_inputs
            .iter()
            .find(|input| input.input_serial_id == splice.input_serial_id)
            .ok_or_else(|| {
                ContractError::InvalidFundingInput(format!(
                    "splice input serial id {} was not found in the offer",
                    splice.input_serial_id
                ))
            })?;
        let input_index = splice.input_index;
        let funding_pubkey = &splice.funding_pubkey;
        if let Some(half) = splice_signature(signed_funding_psbt, input_index, funding_pubkey) {
            verify_splice_half(
                &secp,
                &transactions.fund,
                input_index,
                input,
                &half.to_vec(),
                funding_pubkey,
            )?;
            funding_psbt.inputs[input_index]
                .partial_sigs
                .insert(bitcoin::PublicKey::new(*funding_pubkey), half);
        } else if !signed_funding_psbt.inputs[input_index]
            .partial_sigs
            .is_empty()
        {
            return Err(ContractError::InvalidSignature(format!(
                "splice input {input_index} has no signature by {funding_pubkey}"
            )));
        } else {
            missing_splice_inputs.push(splice.input_serial_id);
        }
    }

    let accept = AcceptDlc {
        protocol_version: offer.protocol_version,
        temporary_contract_id: offer.temporary_contract_id,
        accept_collateral,
        funding_pubkey: party.funding_pubkey,
        payout_spk: party.payout_spk,
        payout_serial_id,
        funding_inputs: party.funding_inputs,
        change_spk: party.change_spk,
        change_serial_id,
        cet_adaptor_signatures: CetAdaptorSignatures::from(
            signatures.cet_adaptor_signatures.as_slice(),
        ),
        refund_signature,
        negotiation_fields: None,
        tlvs: Default::default(),
    };
    Ok(AcceptResult {
        accept,
        transactions,
        funding_psbt,
        missing_wallet_inputs,
        missing_splice_inputs,
    })
}

/// Verifies an accept message and says what the offering party signs to
/// answer it.
pub fn sign_request(offer: &OfferDlc, accept: &AcceptDlc) -> Result<SignRequest, ContractError> {
    if accept.change_serial_id == offer.fund_output_serial_id {
        return Err(ContractError::InvalidAccept(
            "change serial id must differ from fund output serial id".to_string(),
        ));
    }
    let context = context_from_messages(offer, accept)?;
    let adaptor_points =
        cet_adaptor_points(&context.execution_infos, offer.get_total_collateral())?;
    verify_contract_signatures(
        &Secp256k1::new(),
        &context.transactions,
        &adaptor_points,
        &accept.funding_pubkey,
        &accept.refund_signature,
        &Vec::from(&accept.cet_adaptor_signatures),
        ContractError::InvalidAccept,
    )?;
    Ok(SignRequest {
        contract: ContractSigningRequest::new(
            &context.transactions,
            adaptor_points,
            offer.funding_pubkey,
        )?,
        funding: FundingSigningRequest::new(
            offer,
            &accept.funding_inputs,
            &context.transactions.fund,
            Party::Offer,
        )?,
        offer: offer.clone(),
        accept: accept.clone(),
        transactions: context.transactions,
    })
}

/// Verifies the offering party's signatures and builds the sign message.
///
/// `signed_funding_psbt` is the request's funding PSBT as the signer returned
/// it (see [`FundingSigningRequest`]).
pub fn complete_sign(
    request: SignRequest,
    signatures: ContractSignatures,
    signed_funding_psbt: &Psbt,
) -> Result<SignResult, ContractError> {
    ensure_psbt_matches_funding_transaction(signed_funding_psbt, &request.transactions.fund)?;
    let funding_signatures = extract_funding_signatures(
        &request.offer,
        &request.accept,
        Party::Offer,
        signed_funding_psbt,
    )?;
    complete_sign_with_funding_signatures(request, signatures, funding_signatures)
}

/// [`complete_sign`] with the offering party's funding signatures already in
/// wire form, one per offer funding input in message order; a splice input's
/// is its half signature.
pub(crate) fn complete_sign_with_funding_signatures(
    request: SignRequest,
    signatures: ContractSignatures,
    funding_signatures: FundingSignatures,
) -> Result<SignResult, ContractError> {
    let SignRequest {
        contract,
        offer,
        accept,
        transactions,
        ..
    } = request;
    verify_funding_signatures(
        &Secp256k1::new(),
        &offer,
        &accept,
        Party::Offer,
        &transactions.fund,
        &funding_signatures,
        ContractError::InvalidSignature,
    )?;
    let refund_signature = contract.verify(&transactions, &signatures)?;

    let sign = SignDlc {
        protocol_version: offer.protocol_version,
        contract_id: contract_id_from_transactions(&transactions, &offer.temporary_contract_id),
        cet_adaptor_signatures: CetAdaptorSignatures::from(
            signatures.cet_adaptor_signatures.as_slice(),
        ),
        refund_signature,
        funding_signatures,
        tlvs: Default::default(),
    };
    Ok(SignResult { sign, transactions })
}

/// Verifies a sign message and says what the accepting party signs to
/// complete the funding transaction.
///
/// The three messages are verified with [`verify_signed_contract`] before
/// anything is signed: the offering party's refund and CET adaptor signatures,
/// its funding witnesses and its half of each splice input. The contract is
/// rebuilt under the fee rule its sign message names.
pub fn finalize_request(
    offer: &OfferDlc,
    accept: &AcceptDlc,
    sign: &SignDlc,
) -> Result<FinalizeRequest, ContractError> {
    let funding_transaction = verify_signed_contract(offer, accept, sign)?
        .into_transactions()
        .fund;
    Ok(FinalizeRequest {
        funding: FundingSigningRequest::new(
            offer,
            &accept.funding_inputs,
            &funding_transaction,
            Party::Accept,
        )?,
        offer: offer.clone(),
        accept: accept.clone(),
        sign: sign.clone(),
        funding_transaction,
    })
}

/// Verifies the accepting party's funding signatures and completes the funding
/// transaction, ready to broadcast.
///
/// `signed_funding_psbt` is the request's funding PSBT as the signer returned
/// it (see [`FundingSigningRequest`]), or the [`AcceptResult::funding_psbt`]
/// holding the funding inputs signed at accept, with any remaining wallet
/// inputs signed (finalized or partially signed). For a contract the accepting
/// party puts no inputs into and splices nothing, the unsigned PSBT is enough.
pub fn complete_finalize(
    request: FinalizeRequest,
    signed_funding_psbt: &Psbt,
) -> Result<Transaction, ContractError> {
    ensure_psbt_matches_funding_transaction(signed_funding_psbt, &request.funding_transaction)?;
    let funding_signatures = extract_funding_signatures(
        &request.offer,
        &request.accept,
        Party::Accept,
        signed_funding_psbt,
    )?;
    complete_finalize_with_funding_signatures(request, funding_signatures, signed_funding_psbt)
}

/// [`complete_finalize`] with the accepting party's wallet witnesses already
/// in wire form, one per accept funding input in message order, and its splice
/// halves as partial signatures in `splice_signatures`, a funding PSBT already
/// verified against the funding transaction.
///
/// This is the one place a funding transaction is completed: every witness in
/// it is verified, the offering party's by [`finalize_request`] and the
/// accepting party's here.
pub(crate) fn complete_finalize_with_funding_signatures(
    request: FinalizeRequest,
    funding_signatures: FundingSignatures,
    splice_signatures: &Psbt,
) -> Result<Transaction, ContractError> {
    let FinalizeRequest {
        offer,
        accept,
        sign,
        funding_transaction: unsigned,
        ..
    } = request;
    let secp = Secp256k1::new();
    verify_funding_signatures(
        &secp,
        &offer,
        &accept,
        Party::Accept,
        &unsigned,
        &funding_signatures,
        ContractError::InvalidSignature,
    )?;

    let mut funding_transaction = unsigned.clone();
    apply_funding_signatures(
        &mut funding_transaction,
        &offer,
        &accept,
        Party::Offer,
        &sign.funding_signatures,
    )?;
    apply_funding_signatures(
        &mut funding_transaction,
        &offer,
        &accept,
        Party::Accept,
        &funding_signatures,
    )?;

    // Both halves sign the unsigned funding transaction: a SegWit sighash does
    // not commit to the other inputs' witnesses.
    for (input, offer_signature) in offer
        .funding_inputs
        .iter()
        .zip(&sign.funding_signatures.funding_signatures)
    {
        let Some(dlc_input) = &input.dlc_input else {
            continue;
        };
        let input_index = funding_input_index(&offer, &accept, input.input_serial_id)?;
        let funding_pubkey = &dlc_input.remote_fund_pubkey;
        let accept_half =
            required_splice_signature(splice_signatures, input_index, funding_pubkey)?;
        verify_splice_half(
            &secp,
            &unsigned,
            input_index,
            input,
            &accept_half,
            funding_pubkey,
        )?;
        // `finalize_request` verified the offering party's half.
        funding_transaction.input[input_index].witness =
            ddk_dlc::dlc_input::combine_dlc_input_signatures(
                &input.into(),
                &accept_half,
                splice_half(
                    input.input_serial_id,
                    dlc_input,
                    offer_signature,
                    ContractError::InvalidSign,
                )?,
                funding_pubkey,
                &dlc_input.local_fund_pubkey,
            )?;
    }
    Ok(funding_transaction)
}

/// The offer's splice inputs, each with its DLC input.
fn splice_inputs(offer: &OfferDlc) -> impl Iterator<Item = (&FundingInput, &DlcInput)> {
    offer
        .funding_inputs
        .iter()
        .filter_map(|input| input.dlc_input.as_ref().map(|dlc_input| (input, dlc_input)))
}

/// Verifies this party's half of a splice input's 2-of-2 signature, as its
/// signer left it in the funding PSBT: a DER signature with `SIGHASH_ALL`, by
/// `funding_pubkey`, over the unsigned funding transaction.
fn verify_splice_half(
    secp: &Secp256k1<All>,
    funding_transaction: &Transaction,
    input_index: usize,
    input: &FundingInput,
    half: &[u8],
    funding_pubkey: &PublicKey,
) -> Result<(), ContractError> {
    ddk_dlc::dlc_input::verify_dlc_funding_input_signature(
        secp,
        funding_transaction,
        input_index,
        &input.into(),
        half.to_vec(),
        funding_pubkey,
    )
    .map_err(|e| {
        ContractError::InvalidSignature(format!(
            "splice input {input_index}: the half signed by {funding_pubkey}: {e}"
        ))
    })
}

impl ContractSigningRequest {
    pub(crate) fn new(
        transactions: &DlcTransactions,
        adaptor_points: Vec<(usize, PublicKey)>,
        funding_pubkey: PublicKey,
    ) -> Result<Self, ContractError> {
        Ok(Self {
            funding_pubkey,
            refund: funding_spend_psbt(transactions, &transactions.refund)?,
            cets: transactions
                .cets
                .iter()
                .map(|cet| funding_spend_psbt(transactions, cet))
                .collect::<Result<_, _>>()?,
            adaptor_points,
        })
    }

    /// Verifies a signer's answer against the transactions this request was
    /// made from, and returns the refund signature in the form the messages
    /// carry.
    fn verify(
        &self,
        transactions: &DlcTransactions,
        signatures: &ContractSignatures,
    ) -> Result<Signature, ContractError> {
        let refund = signatures.refund_signature;
        if refund.sighash_type != EcdsaSighashType::All {
            return Err(ContractError::InvalidSignature(format!(
                "the refund is signed with {}, SIGHASH_ALL is required",
                refund.sighash_type
            )));
        }
        verify_contract_signatures(
            &Secp256k1::new(),
            transactions,
            &self.adaptor_points,
            &self.funding_pubkey,
            &refund.signature,
            &signatures.cet_adaptor_signatures,
            ContractError::InvalidSignature,
        )?;
        Ok(refund.signature)
    }
}

impl FundingSigningRequest {
    /// Takes the accepting party's funding inputs rather than its message, so
    /// the request can be made while the accept message is being made.
    fn new(
        offer: &OfferDlc,
        accept_funding_inputs: &[FundingInput],
        funding_transaction: &Transaction,
        party: Party,
    ) -> Result<Self, ContractError> {
        let own_inputs = match party {
            Party::Offer => offer.funding_inputs.as_slice(),
            Party::Accept => accept_funding_inputs,
        };
        let mut wallet_inputs: Vec<WalletInputToSign> = own_inputs
            .iter()
            .filter(|input| input.dlc_input.is_none())
            .map(|input| {
                Ok(WalletInputToSign {
                    input_serial_id: input.input_serial_id,
                    input_index: funding_input_position(
                        offer,
                        accept_funding_inputs,
                        input.input_serial_id,
                    )?,
                    prevout: previous_output(input)?.1,
                })
            })
            .collect::<Result<_, ContractError>>()?;
        wallet_inputs.sort_by_key(|input| input.input_index);

        // Only the offering party contributes splice inputs, and both parties
        // sign half of each: the offering party with the input's local key,
        // the accepting party with its remote key.
        let mut splice_inputs: Vec<SpliceInputToSign> = splice_inputs(offer)
            .map(|(input, dlc_input)| {
                Ok(SpliceInputToSign {
                    input_serial_id: input.input_serial_id,
                    input_index: funding_input_position(
                        offer,
                        accept_funding_inputs,
                        input.input_serial_id,
                    )?,
                    funding_pubkey: match party {
                        Party::Offer => dlc_input.local_fund_pubkey,
                        Party::Accept => dlc_input.remote_fund_pubkey,
                    },
                    temporary_contract_id: prior_temporary_contract_id(input, dlc_input)?,
                })
            })
            .collect::<Result<_, ContractError>>()?;
        splice_inputs.sort_by_key(|input| input.input_index);

        Ok(Self {
            psbt: build_funding_psbt(offer, accept_funding_inputs, funding_transaction.clone())?,
            wallet_inputs,
            splice_inputs,
        })
    }
}

/// A transaction spending the contract's 2-of-2 funding output, as a PSBT
/// carrying everything a signer needs to compute its sighash.
fn funding_spend_psbt(
    transactions: &DlcTransactions,
    transaction: &Transaction,
) -> Result<Psbt, ContractError> {
    let mut psbt = Psbt::from_unsigned_tx(transaction.clone())
        .map_err(|e| ContractError::PsbtMismatch(format!("could not create PSBT: {e}")))?;
    let input = &mut psbt.inputs[0];
    input.witness_utxo = Some(transactions.get_fund_output().clone());
    input.witness_script = Some(transactions.funding_witness_script.clone());
    input.sighash_type = Some(EcdsaSighashType::All.into());
    Ok(psbt)
}

// The signer in this process. The key-in-process lifecycle functions answer
// a request with these, exactly as a signer elsewhere would: from the PSBTs.

/// Answers a contract signing request with the contract funding key.
///
/// `error` attributes a key that is not the requested one to the message the
/// caller is building.
pub(crate) fn sign_contract(
    request: &ContractSigningRequest,
    funding_secret_key: &SecretKey,
    error: fn(String) -> ContractError,
) -> Result<ContractSignatures, ContractError> {
    let secp = Secp256k1::new();
    ensure_funding_key(&secp, funding_secret_key, &request.funding_pubkey, error)?;
    let (refund_sighash, sighash_type) = psbt_sighash(&request.refund, 0)?;
    let refund_signature = bitcoin::ecdsa::Signature {
        signature: secp.sign_ecdsa_low_r(&refund_sighash, funding_secret_key),
        sighash_type,
    };
    // A CET is signed once per outcome combination; its sighash is computed once.
    let cet_sighashes = request
        .cets
        .iter()
        .map(|cet| Ok(psbt_sighash(cet, 0)?.0))
        .collect::<Result<Vec<_>, ContractError>>()?;
    let cet_adaptor_signatures = request
        .adaptor_points
        .iter()
        .map(|(cet_index, adaptor_point)| {
            EcdsaAdaptorSignature::encrypt(
                &secp,
                &cet_sighashes[*cet_index],
                funding_secret_key,
                adaptor_point,
            )
        })
        .collect();
    Ok(ContractSignatures {
        refund_signature,
        cet_adaptor_signatures,
    })
}

/// Signs this party's half of each splice input `keys` has a key for, as a
/// partial signature in `psbt`. A splice input without a key is left as it
/// is, for a half that is already there; completion rejects a missing one.
pub(crate) fn sign_splice_inputs(
    request: &FundingSigningRequest,
    keys: &[DlcInputSigningKey],
    psbt: &mut Psbt,
) -> Result<(), ContractError> {
    let secp = Secp256k1::new();
    for splice in &request.splice_inputs {
        let Some(key) = keys
            .iter()
            .find(|key| key.input_serial_id == splice.input_serial_id)
        else {
            continue;
        };
        if PublicKey::from_secret_key(&secp, &key.prior_funding_secret_key) != splice.funding_pubkey
        {
            return Err(ContractError::InvalidFundingInput(format!(
                "prior funding secret key for DLC input serial id {} does not match the funding \
                 public key {} this party signs it with",
                splice.input_serial_id, splice.funding_pubkey
            )));
        }
        let (sighash, sighash_type) = psbt_sighash(&request.psbt, splice.input_index)?;
        let signature = bitcoin::ecdsa::Signature {
            signature: secp.sign_ecdsa_low_r(&sighash, &key.prior_funding_secret_key),
            sighash_type,
        };
        psbt.inputs
            .get_mut(splice.input_index)
            .ok_or_else(|| {
                ContractError::PsbtMismatch(format!(
                    "PSBT input {} does not exist",
                    splice.input_index
                ))
            })?
            .partial_sigs
            .insert(bitcoin::PublicKey::new(splice.funding_pubkey), signature);
    }
    Ok(())
}

/// The sighash of a PSBT input, computed from the PSBT the way any PSBT signer
/// computes it.
fn psbt_sighash(
    psbt: &Psbt,
    input_index: usize,
) -> Result<(Message, EcdsaSighashType), ContractError> {
    psbt.sighash_ecdsa(input_index, &mut SighashCache::new(&psbt.unsigned_tx))
        .map_err(|e| {
            ContractError::PsbtMismatch(format!(
                "could not compute the sighash of PSBT input {input_index}: {e}"
            ))
        })
}
