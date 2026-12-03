//! Offer acceptance and transaction reconstruction.

use ddk_dlc::secp256k1_zkp::{PublicKey, Secp256k1, SecretKey};
use ddk_dlc::DlcTransactions;
use ddk_messages::{AcceptDlc, OfferDlc, SignDlc};

use super::context::{
    cet_adaptor_points, context_from_messages, signed_context, verify_contract_signatures,
    ContractContext,
};
use super::create::{validate_announcements, validate_offer, validate_offer_terms};
use super::error::ContractError;
use super::external::{accept_request, complete_accept, sign_contract};
use super::types::{AcceptOfferParams, AcceptResult};

/// Validates an offer and creates the accepting party's wire message.
///
/// The accept collateral is the offer's total collateral minus the offer
/// collateral. The returned [`AcceptResult`] carries the accept message to
/// send back, the rebuilt contract transactions, and a funding PSBT ready for
/// the PSBT signing layer. Serial ids are randomly generated when omitted.
///
/// `funding_secret_key` is the accepting party's DLC funding key, used here to
/// produce CET adaptor signatures and the refund signature. It must match
/// `params.party.funding_pubkey`. A signer that keeps the key outside the
/// process goes through [`external::accept_request`](super::external::accept_request)
/// instead; this is that request answered in the process.
pub fn accept_offer(
    offer: &OfferDlc,
    params: AcceptOfferParams,
    funding_secret_key: &SecretKey,
) -> Result<AcceptResult, ContractError> {
    let AcceptOfferParams {
        party,
        min_timeout_interval,
        max_timeout_interval,
        now_unix,
    } = params;
    validate_offer(offer, min_timeout_interval, max_timeout_interval, now_unix)?;
    let request = accept_request(offer, party)?;
    let signatures = sign_contract(
        request.contract(),
        funding_secret_key,
        ContractError::InvalidAccept,
    )?;
    let funding_psbt = request.funding().psbt.clone();
    complete_accept(request, signatures, &funding_psbt)
}

/// Validates an accept message against its offer, without any policy.
///
/// Runs [`validate_offer_structure`] on the offer, then the accept's protocol
/// rules ([`AcceptDlc::validate_terms`]), then rebuilds the contract
/// transactions, which checks that the collateral adds up to the total and
/// that the funding inputs pay for it, and verifies the accepting party's
/// refund and CET adaptor signatures against them. Accept-side splice inputs
/// are refused, as everywhere in this API.
///
/// No timeout or clock is involved: those judge the offer, and the offering
/// party applied them when it built it. [`sign_accept`](super::sign_accept)
/// runs the same checks before it signs.
pub fn validate_accept(offer: &OfferDlc, accept: &AcceptDlc) -> Result<(), ContractError> {
    let _ = verified_accept_context(offer, accept)?;
    validate_announcements(offer)
}

/// The contract rebuilt from an offer and an accept that pass
/// [`validate_accept`] apart from the oracle announcement check, with the CET
/// adaptor points both parties sign over.
///
/// The offering party signs from this: it chose the oracles, so an oracle
/// convention the standard check refuses, such as one nonce per enum outcome,
/// does not stop it from signing.
pub(crate) fn verified_accept_context(
    offer: &OfferDlc,
    accept: &AcceptDlc,
) -> Result<(ContractContext, Vec<(usize, PublicKey)>), ContractError> {
    validate_offer_terms(offer)?;
    accept
        .validate_terms(offer)
        .map_err(|e| ContractError::InvalidAccept(e.to_string()))?;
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
    Ok((context, adaptor_points))
}

/// Rebuilds the unsigned funding, CET, and refund transactions from wire messages.
///
/// The result is deterministic: both parties rebuild identical transactions
/// from the same offer and accept messages, so neither has to trust
/// transaction data supplied by the other.
pub fn create_dlc_transactions(
    offer: &OfferDlc,
    accept: &AcceptDlc,
) -> Result<DlcTransactions, ContractError> {
    Ok(context_from_messages(offer, accept)?.transactions)
}

/// Rebuilds a signed contract's transactions under the [`ddk_dlc::FeeRule`]
/// whose funding transaction matches `sign`'s contract id.
///
/// Tries [`ddk_dlc::FeeRule::CounterpartyPayout`] first, then
/// [`ddk_dlc::FeeRule::OwnPayoutOnly`]. Fails when neither rule matches.
pub fn create_signed_dlc_transactions(
    offer: &OfferDlc,
    accept: &AcceptDlc,
    sign: &SignDlc,
) -> Result<DlcTransactions, ContractError> {
    Ok(signed_context(offer, accept, sign)?.transactions)
}
