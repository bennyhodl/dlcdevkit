//! Internal reconstruction and validation of contract state from wire messages.
//!
//! Nothing in this module is persisted. Every lifecycle operation rebuilds the
//! transactions it needs from the offer and accept messages so that callers
//! never have to supply, store, or trust intermediate transaction data.

use bitcoin::consensus::Decodable;
use bitcoin::{Amount, OutPoint, ScriptBuf, Transaction, TxOut, Witness};
use ddk_dlc::secp256k1_zkp::{
    ecdsa::Signature, All, EcdsaAdaptorSignature, PublicKey, Secp256k1, SecretKey,
};
use ddk_dlc::{DlcTransactions, FeeRule, PartyParams as DlcPartyParams, TxInputInfo};
use ddk_manager::contract::contract_info::ContractInfo as ExecutionContractInfo;
use ddk_manager::contract::transactions::{build_contract_transactions, ContractTransactions};
use ddk_manager::contract::AdaptorInfo;
use ddk_messages::{
    AcceptDlc, DlcInput, FundingInput, FundingSignature, FundingSignatures, OfferDlc, SignDlc,
};

use super::error::ContractError;
use super::types::Party;
use super::PROTOCOL_VERSION;

/// Contract data rebuilt from the offer and accept messages.
pub(crate) struct ContractContext {
    pub execution_infos: Vec<ExecutionContractInfo>,
    pub cet_ranges: Vec<std::ops::Range<usize>>,
    pub transactions: DlcTransactions,
}

/// Validates an offer/accept pair and rebuilds the contract transactions.
pub(crate) fn context_from_messages(
    offer: &OfferDlc,
    accept: &AcceptDlc,
) -> Result<ContractContext, ContractError> {
    context_from_messages_with_fee_rule(offer, accept, FeeRule::default())
}

/// Rebuilds a signed contract under the [`FeeRule`] whose funding transaction
/// matches the sign message's contract id.
///
/// The two rules give different funding transactions when one party funds the
/// whole contract. The contract id comes from the funding transaction that
/// both parties signed, so only the rule the contract was built with matches
/// it. [`FeeRule::CounterpartyPayout`] is tried first. If it cannot build the
/// transactions, or its contract id does not match, [`FeeRule::OwnPayoutOnly`]
/// is tried. If neither rule matches, the error from the first rule is
/// returned.
///
/// Use this only for a contract that is already signed. New contracts use
/// [`context_from_messages`].
pub(crate) fn signed_context(
    offer: &OfferDlc,
    accept: &AcceptDlc,
    sign: &SignDlc,
) -> Result<ContractContext, ContractError> {
    let rebuild = |rule| {
        let context = context_from_messages_with_fee_rule(offer, accept, rule)?;
        ensure_sign_message(offer, sign, &context)?;
        Ok(context)
    };
    // The inputs of an OwnPayoutOnly contract can be too small for the
    // CounterpartyPayout fee, so a build error also moves to the next rule.
    rebuild(FeeRule::default())
        .or_else(|current_error| rebuild(FeeRule::OwnPayoutOnly).map_err(|_| current_error))
}

fn context_from_messages_with_fee_rule(
    offer: &OfferDlc,
    accept: &AcceptDlc,
    fee_rule: FeeRule,
) -> Result<ContractContext, ContractError> {
    // Only what rebuilding needs: the two messages belong to one contract. The
    // accept's negotiation rules (`AcceptDlc::validate_terms`) are checked when
    // the accept is made and when it is signed, not here, so a contract that
    // was negotiated under earlier rules still rebuilds for settlement,
    // refund, or splice.
    ensure_protocol_version(offer.protocol_version, ContractError::InvalidOffer)?;
    ensure_protocol_version(accept.protocol_version, ContractError::InvalidAccept)?;
    if offer.protocol_version != accept.protocol_version {
        return Err(ContractError::InvalidAccept(
            "offer and accept protocol versions differ".to_string(),
        ));
    }
    if offer.temporary_contract_id != accept.temporary_contract_id {
        return Err(ContractError::InvalidAccept(
            "accept message references a different temporary contract id".to_string(),
        ));
    }
    if accept.negotiation_fields.is_some() {
        return Err(ContractError::InvalidAccept(
            "negotiation fields are not supported by the stateless API".to_string(),
        ));
    }
    validate_offer_funding_inputs(&offer.funding_inputs)?;
    ensure_no_dlc_inputs(&accept.funding_inputs)?;
    ensure_unique_input_serial_ids(offer, &accept.funding_inputs)?;

    let accept_params = dlc_party_params(
        accept.funding_pubkey,
        accept.payout_spk.clone(),
        accept.payout_serial_id,
        accept.change_spk.clone(),
        accept.change_serial_id,
        accept.accept_collateral,
        &accept.funding_inputs,
    )?;
    build_context_with_fee_rule(offer, &accept_params, fee_rule)
}

/// Rebuilds the contract transactions from an offer and the accepting party's
/// parameters. Used by [`context_from_messages`] and by accept-message creation
/// before the accept message exists.
pub(crate) fn build_context(
    offer: &OfferDlc,
    accept_params: &DlcPartyParams,
) -> Result<ContractContext, ContractError> {
    build_context_with_fee_rule(offer, accept_params, FeeRule::default())
}

fn build_context_with_fee_rule(
    offer: &OfferDlc,
    accept_params: &DlcPartyParams,
    fee_rule: FeeRule,
) -> Result<ContractContext, ContractError> {
    let offer_params = dlc_party_params(
        offer.funding_pubkey,
        offer.payout_spk.clone(),
        offer.payout_serial_id,
        offer.change_spk.clone(),
        offer.change_serial_id,
        offer.offer_collateral,
        &offer.funding_inputs,
    )?;
    let execution_infos = execution_infos(offer)?;
    let ContractTransactions {
        transactions,
        cet_ranges,
    } = build_contract_transactions(
        &offer_params,
        accept_params,
        &execution_infos,
        &offer.tlvs,
        &offer.into(),
        fee_rule,
    )?;
    Ok(ContractContext {
        execution_infos,
        cet_ranges,
        transactions,
    })
}

pub(crate) fn dlc_party_params(
    funding_pubkey: PublicKey,
    payout_script_pubkey: ScriptBuf,
    payout_serial_id: u64,
    change_script_pubkey: ScriptBuf,
    change_serial_id: u64,
    collateral: Amount,
    funding_inputs: &[FundingInput],
) -> Result<DlcPartyParams, ContractError> {
    let (inputs, input_amount) = tx_input_infos(funding_inputs)?;
    Ok(DlcPartyParams {
        fund_pubkey: funding_pubkey,
        change_script_pubkey,
        change_serial_id,
        payout_script_pubkey,
        payout_serial_id,
        inputs,
        dlc_inputs: funding_inputs
            .iter()
            .filter(|input| input.dlc_input.is_some())
            .map(|input| input.into())
            .collect(),
        input_amount,
        collateral,
    })
}

fn tx_input_infos(
    funding_inputs: &[FundingInput],
) -> Result<(Vec<TxInputInfo>, Amount), ContractError> {
    let mut input_amount = Amount::ZERO;
    let mut inputs = Vec::with_capacity(funding_inputs.len());
    for input in funding_inputs {
        let (outpoint, prevout) = previous_output(input)?;
        input_amount += prevout.value;
        inputs.push(TxInputInfo {
            outpoint,
            max_witness_len: input.max_witness_len as usize,
            redeem_script: input.redeem_script.clone(),
            serial_id: input.input_serial_id,
        });
    }
    Ok((inputs, input_amount))
}

/// The outpoint a funding input spends and the output found there.
pub(crate) fn previous_output(input: &FundingInput) -> Result<(OutPoint, TxOut), ContractError> {
    let previous_transaction = decode_previous_transaction(input)?;
    let prevout = previous_transaction
        .output
        .get(input.prev_tx_vout as usize)
        .ok_or_else(|| {
            ContractError::InvalidFundingInput(format!(
                "previous output {} does not exist",
                input.prev_tx_vout
            ))
        })?
        .clone();
    let outpoint = OutPoint {
        txid: previous_transaction.compute_txid(),
        vout: input.prev_tx_vout,
    };
    Ok((outpoint, prevout))
}

/// The adaptor point of every CET adaptor signature a contract needs, in
/// signature order, each with the index of the CET it signs.
///
/// The points depend only on the offer: its oracle announcements, outcomes and
/// total collateral. Both parties' adaptor signatures are made over the same
/// points, so one computation serves verifying the counterparty's signatures
/// and asking for this party's.
pub(crate) fn cet_adaptor_points(
    execution_infos: &[ExecutionContractInfo],
    total_collateral: Amount,
) -> Result<Vec<(usize, PublicKey)>, ContractError> {
    let secp = Secp256k1::verification_only();
    let mut points = Vec::new();
    // Each contract info's CETs follow the previous one's, one per payout, as
    // `ddk_manager::contract::transactions::build_contract_transactions` lays
    // them out.
    let mut first_cet = 0;
    for info in execution_infos {
        points.extend(
            info.get_adaptor_points(&secp, total_collateral)?
                .into_iter()
                .map(|(cet_index, point)| (first_cet + cet_index, point)),
        );
        first_cet += info.get_payouts(total_collateral)?.len();
    }
    Ok(points)
}

/// Verifies one party's refund signature and CET adaptor signatures against
/// the contract's transactions and adaptor points.
///
/// `error` attributes failures to where the signatures came from: the
/// counterparty's accept or sign message, or this party's own signer.
pub(crate) fn verify_contract_signatures(
    secp: &Secp256k1<All>,
    transactions: &DlcTransactions,
    adaptor_points: &[(usize, PublicKey)],
    funding_pubkey: &PublicKey,
    refund_signature: &Signature,
    adaptor_signatures: &[EcdsaAdaptorSignature],
    error: fn(String) -> ContractError,
) -> Result<(), ContractError> {
    verify_refund_signature(secp, transactions, funding_pubkey, refund_signature, error)?;
    if adaptor_signatures.len() != adaptor_points.len() {
        return Err(error(format!(
            "expected {} CET adaptor signatures, received {}",
            adaptor_points.len(),
            adaptor_signatures.len()
        )));
    }
    let funding_script = &transactions.funding_witness_script;
    let funding_value = transactions.get_fund_output().value;
    for (index, ((cet_index, adaptor_point), signature)) in
        adaptor_points.iter().zip(adaptor_signatures).enumerate()
    {
        ddk_dlc::verify_cet_adaptor_sig_from_point(
            secp,
            signature,
            &transactions.cets[*cet_index],
            adaptor_point,
            funding_pubkey,
            funding_script,
            funding_value,
        )
        .map_err(|e| error(format!("invalid CET adaptor signature {index}: {e}")))?;
    }
    Ok(())
}

/// Verifies one party's refund transaction signature.
pub(crate) fn verify_refund_signature(
    secp: &Secp256k1<All>,
    transactions: &DlcTransactions,
    funding_pubkey: &PublicKey,
    refund_signature: &Signature,
    error: fn(String) -> ContractError,
) -> Result<(), ContractError> {
    ddk_dlc::verify_tx_input_sig(
        secp,
        refund_signature,
        &transactions.refund,
        0,
        &transactions.funding_witness_script,
        transactions.get_fund_output().value,
        funding_pubkey,
    )
    .map_err(|e| error(format!("invalid refund signature: {e}")))
}

/// Verifies one party's CET adaptor signatures.
///
/// Returns, for each execution info, its adaptor information and the index of
/// its first adaptor signature, which settlement needs to find the CET and
/// adaptor signature for an outcome. Every signature must be used: a set with
/// extra signatures is rejected.
pub(crate) fn verify_adaptor_signatures(
    secp: &Secp256k1<All>,
    context: &ContractContext,
    total_collateral: Amount,
    funding_pubkey: PublicKey,
    signatures: &[EcdsaAdaptorSignature],
    error: fn(String) -> ContractError,
) -> Result<Vec<(AdaptorInfo, usize)>, ContractError> {
    let funding_value = context.transactions.get_fund_output().value;
    let mut adaptor_infos = Vec::with_capacity(context.execution_infos.len());
    let mut signature_index = 0;
    for (info, range) in context.execution_infos.iter().zip(&context.cet_ranges) {
        let (adaptor_info, next_index) = info
            .verify_and_get_adaptor_info(
                secp,
                total_collateral,
                &funding_pubkey,
                &context.transactions.funding_witness_script,
                funding_value,
                &context.transactions.cets[range.clone()],
                signatures,
                signature_index,
            )
            .map_err(|e| error(format!("invalid CET adaptor signatures: {e}")))?;
        adaptor_infos.push((adaptor_info, signature_index));
        signature_index = next_index;
    }
    if signature_index != signatures.len() {
        return Err(error(format!(
            "received {} adaptor signatures but used {}",
            signatures.len(),
            signature_index
        )));
    }
    Ok(adaptor_infos)
}

/// Verifies one party's funding signatures, one per funding input of that
/// party in message order, against the unsigned funding transaction.
///
/// Each ordinary input's witness must spend its previous output (see
/// [`ddk_dlc::verify_funding_witness`]). Each splice input, which only the
/// offering party contributes, carries the offering party's half of the
/// previous contract's 2-of-2 signature (see [`splice_half`]), which must
/// verify against that contract's offer-side funding key
/// (`local_fund_pubkey`).
///
/// A witness whose script type cannot be checked fails with
/// [`ContractError::UnverifiableFundingWitness`], and one longer than its
/// input's `max_witness_len` with [`ContractError::FundingWitnessTooLong`].
/// `error` attributes any other failure to where the signatures came from:
/// the counterparty's sign message, or this party's own signer.
pub(crate) fn verify_funding_signatures(
    secp: &Secp256k1<All>,
    offer: &OfferDlc,
    accept: &AcceptDlc,
    party: Party,
    funding_transaction: &Transaction,
    signatures: &FundingSignatures,
    error: fn(String) -> ContractError,
) -> Result<(), ContractError> {
    let inputs = party_funding_inputs(offer, accept, party);
    let signatures = &signatures.funding_signatures;
    if signatures.len() != inputs.len() {
        return Err(error(format!(
            "expected {} funding signatures, one per funding input, received {}",
            inputs.len(),
            signatures.len()
        )));
    }
    let prevouts = funding_prevouts(offer, accept)?;
    for (input, signature) in inputs.iter().zip(signatures) {
        let input_serial_id = input.input_serial_id;
        let input_index = funding_input_index(offer, accept, input_serial_id)?;
        match &input.dlc_input {
            Some(dlc_input) => ddk_dlc::dlc_input::verify_dlc_funding_input_signature(
                secp,
                funding_transaction,
                input_index,
                &input.into(),
                splice_half(input_serial_id, dlc_input, signature, error)?.to_vec(),
                &dlc_input.local_fund_pubkey,
            )
            .map_err(|e| {
                error(format!(
                    "invalid funding signature for input serial id {input_serial_id}: {e}"
                ))
            })?,
            None => verify_wallet_funding_witness(
                secp,
                funding_transaction,
                input_index,
                input,
                &prevouts,
                &funding_witness(signature),
                error,
            )?,
        }
    }
    Ok(())
}

/// The offering party's half of a splice input's 2-of-2 signature, from its
/// funding signature for the input.
///
/// The funding signature is the half alone, or the half followed by the
/// serialized offer-side funding key it is checked against (the shape some
/// wallets send). Anything else is rejected rather than silently dropped, and
/// `error` attributes the rejection to where the funding signature came from.
pub(crate) fn splice_half<'a>(
    input_serial_id: u64,
    dlc_input: &DlcInput,
    signature: &'a FundingSignature,
    error: fn(String) -> ContractError,
) -> Result<&'a [u8], ContractError> {
    match signature.witness_elements.as_slice() {
        [half] => Ok(&half.witness),
        [half, key] if key.witness == dlc_input.local_fund_pubkey.serialize() => Ok(&half.witness),
        elements => Err(error(format!(
            "DLC input serial id {input_serial_id}: expected the half signature, optionally \
             followed by the offer's previous funding key, got {} witness elements",
            elements.len()
        ))),
    }
}

fn funding_witness(signature: &FundingSignature) -> Witness {
    Witness::from_slice(
        &signature
            .witness_elements
            .iter()
            .map(|element| element.witness.as_slice())
            .collect::<Vec<_>>(),
    )
}

/// Verifies a single ordinary wallet funding witness against `funding_transaction`.
pub(crate) fn verify_wallet_funding_witness(
    secp: &Secp256k1<All>,
    funding_transaction: &Transaction,
    input_index: usize,
    input: &FundingInput,
    prevouts: &[TxOut],
    witness: &Witness,
    error: fn(String) -> ContractError,
) -> Result<(), ContractError> {
    let input_serial_id = input.input_serial_id;
    let (outpoint, _) = previous_output(input)?;
    let input_info = TxInputInfo {
        outpoint,
        max_witness_len: input.max_witness_len as usize,
        redeem_script: input.redeem_script.clone(),
        serial_id: input_serial_id,
    };
    ddk_dlc::verify_funding_witness(
        secp,
        funding_transaction,
        input_index,
        &input_info,
        prevouts,
        witness,
    )
    .map_err(|e| match e {
        ddk_dlc::Error::UnsupportedScriptType => {
            ContractError::UnverifiableFundingWitness { input_serial_id }
        }
        ddk_dlc::Error::WitnessTooLong {
            witness_len,
            max_witness_len,
        } => ContractError::FundingWitnessTooLong {
            input_serial_id,
            witness_len,
            max_witness_len,
        },
        e => error(format!(
            "invalid funding signature for input serial id {input_serial_id}: {e}"
        )),
    })
}

/// The outputs spent by the funding transaction, in its input order (ascending
/// serial id across both parties).
pub(crate) fn funding_prevouts_from_inputs(
    offer: &OfferDlc,
    accept_funding_inputs: &[FundingInput],
) -> Result<Vec<TxOut>, ContractError> {
    let inputs = offer.funding_inputs.iter().chain(accept_funding_inputs);
    let prevouts = inputs
        .clone()
        .map(|input| Ok(previous_output(input)?.1))
        .collect::<Result<Vec<_>, ContractError>>()?;
    let serial_ids = inputs
        .map(|input| input.input_serial_id)
        .collect::<Vec<_>>();
    Ok(ddk_dlc::util::order_by_serial_ids(prevouts, &serial_ids))
}

fn funding_prevouts(offer: &OfferDlc, accept: &AcceptDlc) -> Result<Vec<TxOut>, ContractError> {
    funding_prevouts_from_inputs(offer, &accept.funding_inputs)
}

/// Applies one party's funding witnesses to the funding transaction.
///
/// The witnesses are copied, not checked: verify them with
/// [`verify_funding_signatures`] first.
pub(crate) fn apply_funding_signatures(
    transaction: &mut Transaction,
    offer: &OfferDlc,
    accept: &AcceptDlc,
    party: Party,
    signatures: &FundingSignatures,
) -> Result<(), ContractError> {
    let inputs = party_funding_inputs(offer, accept, party);
    for (input, signature) in inputs.iter().zip(&signatures.funding_signatures) {
        // DLC (splice) inputs are 2-of-2 and completed by combining both
        // halves; their positional signature slot is consumed but skipped here.
        if input.dlc_input.is_some() {
            continue;
        }
        let index = funding_input_index(offer, accept, input.input_serial_id)?;
        transaction.input[index].witness = funding_witness(signature);
    }
    Ok(())
}

/// Maps a funding input serial id to its index in the funding transaction and
/// in the funding PSBT.
///
/// Funding inputs are ordered by ascending serial id across both parties, so an
/// input's position is only known once both messages exist. Fails when the
/// serial id is missing or not unique.
pub fn funding_input_index(
    offer: &OfferDlc,
    accept: &AcceptDlc,
    input_serial_id: u64,
) -> Result<usize, ContractError> {
    funding_input_position(offer, &accept.funding_inputs, input_serial_id)
}

/// [`funding_input_index`] from the accepting party's funding inputs, for
/// before the accept message exists.
pub(crate) fn funding_input_position(
    offer: &OfferDlc,
    accept_funding_inputs: &[FundingInput],
    input_serial_id: u64,
) -> Result<usize, ContractError> {
    let mut serial_ids = offer
        .funding_inputs
        .iter()
        .chain(accept_funding_inputs)
        .map(|input| input.input_serial_id)
        .collect::<Vec<_>>();
    if serial_ids
        .iter()
        .filter(|id| **id == input_serial_id)
        .count()
        != 1
    {
        return Err(ContractError::InvalidFundingInput(format!(
            "funding input serial id {input_serial_id} is not unique"
        )));
    }
    serial_ids.sort_unstable();
    serial_ids
        .iter()
        .position(|id| *id == input_serial_id)
        .ok_or_else(|| {
            ContractError::InvalidFundingInput(format!(
                "funding input serial id {input_serial_id} was not found"
            ))
        })
}

pub(crate) fn party_funding_inputs<'a>(
    offer: &'a OfferDlc,
    accept: &'a AcceptDlc,
    party: Party,
) -> &'a [FundingInput] {
    match party {
        Party::Offer => &offer.funding_inputs,
        Party::Accept => &accept.funding_inputs,
    }
}

/// Converts an offer's contract info into the execution information that
/// builds and signs its CETs, checking that each part's payouts cover every
/// outcome its oracles can attest.
///
/// An empty contract info is left to its owners: `OfferDlc::validate_terms`
/// refuses a disjoint contract with fewer than two parts, and
/// `build_contract_transactions` refuses to build without one.
pub(crate) fn execution_infos(
    offer: &OfferDlc,
) -> Result<Vec<ExecutionContractInfo>, ContractError> {
    let execution_infos = ddk_manager::contract::execution_contract_infos(&offer.contract_info)?;
    for info in &execution_infos {
        info.validate()?;
    }
    Ok(execution_infos)
}

pub(crate) fn ensure_protocol_version(
    version: u32,
    error: fn(String) -> ContractError,
) -> Result<(), ContractError> {
    if version != PROTOCOL_VERSION {
        return Err(error(format!("unsupported DLC protocol version {version}")));
    }
    Ok(())
}

/// Checks that a sign message belongs to the contract rebuilt from the offer
/// and accept messages.
pub(crate) fn ensure_sign_message(
    offer: &OfferDlc,
    sign: &SignDlc,
    context: &ContractContext,
) -> Result<(), ContractError> {
    ensure_protocol_version(sign.protocol_version, ContractError::InvalidSign)?;
    if sign.protocol_version != offer.protocol_version {
        return Err(ContractError::InvalidSign(
            "offer and sign protocol versions differ".to_string(),
        ));
    }
    let expected_contract_id =
        contract_id_from_transactions(&context.transactions, &offer.temporary_contract_id);
    if sign.contract_id != expected_contract_id {
        return Err(ContractError::InvalidSign(
            "sign message contract id does not match the rebuilt funding transaction".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn ensure_funding_key(
    secp: &Secp256k1<All>,
    secret_key: &SecretKey,
    expected_public_key: &PublicKey,
    error: fn(String) -> ContractError,
) -> Result<(), ContractError> {
    if PublicKey::from_secret_key(secp, secret_key) != *expected_public_key {
        return Err(error(
            "funding secret key does not match the funding public key".to_string(),
        ));
    }
    Ok(())
}

/// Rejects DLC (splice) inputs. Used for accept-side funding inputs, which must
/// always be ordinary wallet UTXOs.
pub(crate) fn ensure_no_dlc_inputs(funding_inputs: &[FundingInput]) -> Result<(), ContractError> {
    if funding_inputs.iter().any(|input| input.dlc_input.is_some()) {
        return Err(ContractError::InvalidFundingInput(
            "DLC inputs (splicing) are only supported on the offer side".to_string(),
        ));
    }
    Ok(())
}

/// Validates the offering party's funding inputs, permitting DLC (splice) inputs.
///
/// Ordinary wallet inputs pass through untouched. Each DLC input is checked for
/// consistency: a large-enough witness length, no redeem script, an in-range
/// previous output, and a previous output that is the 2-of-2 funding output of
/// the two funding public keys the input names.
pub(crate) fn validate_offer_funding_inputs(
    funding_inputs: &[FundingInput],
) -> Result<(), ContractError> {
    for input in funding_inputs {
        let Some(dlc_input) = &input.dlc_input else {
            continue;
        };
        if input.max_witness_len as usize <= 108 {
            return Err(ContractError::InvalidFundingInput(
                "DLC input max witness length must be greater than 108".to_string(),
            ));
        }
        if !input.redeem_script.is_empty() {
            return Err(ContractError::InvalidFundingInput(
                "DLC input must not carry a redeem script".to_string(),
            ));
        }
        let previous_transaction = decode_previous_transaction(input)?;
        let prevout = previous_transaction
            .output
            .get(input.prev_tx_vout as usize)
            .ok_or_else(|| {
                ContractError::InvalidFundingInput(format!(
                    "DLC input previous output {} does not exist",
                    input.prev_tx_vout
                ))
            })?;
        let expected_script_pubkey = ddk_dlc::make_funding_redeemscript(
            &dlc_input.local_fund_pubkey,
            &dlc_input.remote_fund_pubkey,
        )
        .to_p2wsh();
        if prevout.script_pubkey != expected_script_pubkey {
            return Err(ContractError::InvalidFundingInput(
                "DLC input previous output is not the 2-of-2 funding output of its funding public \
                 keys"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn ensure_unique_input_serial_ids(
    offer: &OfferDlc,
    accept_funding_inputs: &[FundingInput],
) -> Result<(), ContractError> {
    let mut serial_ids = offer
        .funding_inputs
        .iter()
        .chain(accept_funding_inputs)
        .map(|input| input.input_serial_id)
        .collect::<Vec<_>>();
    serial_ids.sort_unstable();
    if serial_ids.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(ContractError::InvalidFundingInput(
            "funding input serial ids are not unique".to_string(),
        ));
    }
    Ok(())
}

/// Decodes the transaction whose output a funding input spends.
///
/// A funding input carries its previous transaction as consensus bytes so that
/// each party can check the output it spends: its value, its script, and for a
/// splice input, that it is the previous contract's 2-of-2.
pub fn decode_previous_transaction(input: &FundingInput) -> Result<Transaction, ContractError> {
    Transaction::consensus_decode(&mut input.prev_tx.as_slice()).map_err(|e| {
        ContractError::InvalidFundingInput(format!(
            "could not decode the previous transaction of funding input serial id {}: {e}",
            input.input_serial_id
        ))
    })
}

/// Computes the contract id from the rebuilt transactions and the temporary
/// contract id.
pub(crate) fn contract_id_from_transactions(
    transactions: &DlcTransactions,
    temporary_contract_id: &[u8; 32],
) -> [u8; 32] {
    let funding_outpoint = OutPoint::new(
        transactions.fund.compute_txid(),
        transactions.get_fund_output_index() as u32,
    );
    ddk_manager::contract::contract_id_from_outpoint(funding_outpoint, temporary_contract_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddk_messages::lightning::util::ser::Readable;

    #[test]
    fn legacy_contract_with_only_enough_input_value_for_the_old_fee_can_refund() {
        let fixture = include_str!("../../tests/fixtures/pre_rc4_single_funded.txt");
        let bytes = |name: &str| -> Vec<u8> {
            let prefix = format!("{name} ");
            let hex = fixture
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .unwrap();
            hex::decode(hex).unwrap()
        };
        fn message<T: Readable>(bytes: Vec<u8>) -> T {
            T::read(&mut ddk_messages::lightning::io::Cursor::new(bytes)).unwrap()
        }
        let mut offer: OfferDlc = message(bytes("offer"));
        let mut accept: AcceptDlc = message(bytes("accept"));
        let mut sign: SignDlc = message(bytes("sign"));
        let offer_key = SecretKey::from_slice(&bytes("offerer_funding_secret_key")).unwrap();
        let accept_key = SecretKey::from_slice(&bytes("accepter_funding_secret_key")).unwrap();
        let params = dlc_party_params(
            offer.funding_pubkey,
            offer.payout_spk.clone(),
            offer.payout_serial_id,
            offer.change_spk.clone(),
            offer.change_serial_id,
            offer.offer_collateral,
            &offer.funding_inputs,
        )
        .unwrap();
        let (_, fund_fee, cet_fee) = params
            .get_change_output_and_fees(
                offer.get_total_collateral(),
                offer.fee_rate_per_vb,
                Amount::ZERO,
            )
            .unwrap();

        let input = &mut offer.funding_inputs[0];
        let mut previous: Transaction = bitcoin::consensus::deserialize(&input.prev_tx).unwrap();
        previous.output[input.prev_tx_vout as usize].value =
            offer.offer_collateral + fund_fee + cet_fee;
        input.prev_tx = bitcoin::consensus::serialize(&previous);
        let legacy =
            context_from_messages_with_fee_rule(&offer, &accept, FeeRule::OwnPayoutOnly).unwrap();
        assert!(context_from_messages(&offer, &accept).is_err());

        let secp = Secp256k1::new();
        sign.contract_id =
            contract_id_from_transactions(&legacy.transactions, &offer.temporary_contract_id);
        let refund_signature = |key: &SecretKey| {
            ddk_dlc::util::get_raw_sig_for_tx_input(
                &secp,
                &legacy.transactions.refund,
                0,
                &legacy.transactions.funding_witness_script,
                legacy.transactions.get_fund_output().value,
                key,
            )
            .unwrap()
        };
        sign.refund_signature = refund_signature(&offer_key);
        accept.refund_signature = refund_signature(&accept_key);
        let refund = crate::contract::sign_refund(&offer, &accept, &sign, &accept_key).unwrap();
        assert_eq!(
            refund.compute_txid(),
            legacy.transactions.refund.compute_txid()
        );
        assert!(!refund.input[0].witness.is_empty());
        let rebuilt =
            crate::contract::create_signed_dlc_transactions(&offer, &accept, &sign).unwrap();
        assert_eq!(rebuilt.fund, legacy.transactions.fund);

        sign.contract_id[0] ^= 1;
        assert!(signed_context(&offer, &accept, &sign).is_err());
    }
}
