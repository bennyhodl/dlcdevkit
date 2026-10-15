//! Offer creation and validation.

use bitcoin::absolute::LOCK_TIME_THRESHOLD;
use bitcoin::Script;
use ddk_dlc::secp256k1_zkp::Secp256k1;
use ddk_dlc::FundingRequirements;
use ddk_manager::contract::cet_records::validate_cet_records;
use ddk_manager::contract::transactions::offer_funding_requirements;
use ddk_messages::contract_msgs::{ContractInfo, ContractInfoInner};
use ddk_messages::oracle_msgs::OracleInfo;
use ddk_messages::OfferDlc;

use super::context::{dlc_party_params, ensure_protocol_version, validate_offer_funding_inputs};
use super::error::ContractError;
use super::types::{random_serial_id, random_temporary_contract_id, CreateOfferParams};
use super::PROTOCOL_VERSION;

/// Creates an offer message from explicit contract and Bitcoin data.
///
/// No secret key is required: the offer carries the offering party's DLC
/// funding *public* key, and funding inputs are signed later through the PSBT
/// signing layer. Serial ids and the temporary contract id are randomly
/// generated when omitted from `params`.
pub fn create_offer(params: CreateOfferParams) -> Result<OfferDlc, ContractError> {
    let CreateOfferParams {
        chain_hash,
        temporary_contract_id,
        contract_info,
        offer_collateral,
        party,
        fund_output_serial_id,
        fee_rate_per_vb,
        cet_locktime,
        refund_locktime,
        contract_flags,
    } = params;

    let cet_locktime = cet_locktime.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is before the unix epoch")
            .as_secs() as u32
    });
    let mut input_serial_ids = party
        .funding_inputs
        .iter()
        .map(|input| input.input_serial_id)
        .collect::<Vec<_>>();
    input_serial_ids.sort_unstable();
    if input_serial_ids.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(ContractError::InvalidFundingInput(
            "funding input serial ids are not unique".to_string(),
        ));
    }

    let fund_output_serial_id = fund_output_serial_id.unwrap_or_else(random_serial_id);
    let change_serial_id = resolve_change_serial_id(
        party.change_serial_id,
        fund_output_serial_id,
        ContractError::InvalidOffer,
    )?;

    let offer = OfferDlc {
        protocol_version: PROTOCOL_VERSION,
        contract_flags,
        chain_hash,
        temporary_contract_id: temporary_contract_id.unwrap_or_else(random_temporary_contract_id),
        contract_info,
        funding_pubkey: party.funding_pubkey,
        payout_spk: party.payout_spk,
        payout_serial_id: party.payout_serial_id.unwrap_or_else(random_serial_id),
        offer_collateral,
        funding_inputs: party.funding_inputs,
        change_spk: party.change_spk,
        change_serial_id,
        fund_output_serial_id,
        fee_rate_per_vb,
        cet_locktime,
        refund_locktime,
        tlvs: Default::default(),
    };

    let execution_infos = validate_offer_terms(&offer)?;
    // Catch malformed payout or oracle data before the offer leaves this party.
    for info in &execution_infos {
        info.validate()?;
    }

    Ok(offer)
}

/// Resolves a party's `change_serial_id`, rejecting an explicit collision with
/// `fund_output_serial_id` and drawing a non-colliding random id when omitted.
pub(crate) fn resolve_change_serial_id(
    requested: Option<u64>,
    fund_output_serial_id: u64,
    error: fn(String) -> ContractError,
) -> Result<u64, ContractError> {
    match requested {
        Some(id) if id == fund_output_serial_id => Err(error(
            "change serial id must differ from fund output serial id".to_string(),
        )),
        Some(id) => Ok(id),
        None => Ok(loop {
            let candidate = random_serial_id();
            if candidate != fund_output_serial_id {
                break candidate;
            }
        }),
    }
}

/// Rejects malformed multi-oracle bounds (empty announcements, threshold 0, or
/// threshold exceeding announcement count) before calling into helpers that
/// assume at least one announcement and `1 <= threshold <= announcements.len()`.
pub(crate) fn validate_oracle_info_bounds(
    contract_info: &ContractInfo,
) -> Result<(), ContractError> {
    let infos: &[ContractInfoInner] = match contract_info {
        ContractInfo::SingleContractInfo(single) => std::slice::from_ref(&single.contract_info),
        ContractInfo::DisjointContractInfo(disjoint) => &disjoint.contract_infos,
    };
    for info in infos {
        if let OracleInfo::Multi(multi) = &info.oracle_info {
            if multi.oracle_announcements.is_empty() {
                return Err(ContractError::InvalidOffer(
                    "multi-oracle contract must have at least one oracle announcement".to_string(),
                ));
            }
            if multi.threshold == 0
                || usize::from(multi.threshold) > multi.oracle_announcements.len()
            {
                return Err(ContractError::InvalidOffer(format!(
                    "multi-oracle threshold {} must be between 1 and {} announcements",
                    multi.threshold,
                    multi.oracle_announcements.len()
                )));
            }
        }
    }
    Ok(())
}

/// Validates an offer's protocol structure and CET records without applying a
/// timeout policy, clock check, or oracle announcement validation.
///
/// Used by [`external::accept_request`](super::external::accept_request) so
/// callers can supply their own timeout policy and oracle announcement
/// validation (including non-standard announcement conventions such as extra
/// enum nonces).
pub(crate) fn validate_offer_terms(
    offer: &OfferDlc,
) -> Result<Vec<ddk_manager::contract::contract_info::ContractInfo>, ContractError> {
    ensure_protocol_version(offer.protocol_version, ContractError::InvalidOffer)?;
    validate_offer_funding_inputs(&offer.funding_inputs)?;
    ddk_dlc::util::validate_fee_rate(offer.fee_rate_per_vb)
        .map_err(|e| ContractError::InvalidOffer(format!("invalid fee rate: {e}")))?;
    if offer.offer_collateral > offer.get_total_collateral() {
        return Err(ContractError::InvalidOffer(
            "offer collateral exceeds total collateral".to_string(),
        ));
    }
    if let ContractInfo::DisjointContractInfo(disjoint) = &offer.contract_info {
        if disjoint.contract_infos.len() < 2 {
            return Err(ContractError::InvalidOffer(
                "Need at least two contract infos for disjoint contract".to_string(),
            ));
        }
    }
    validate_oracle_info_bounds(&offer.contract_info)?;
    offer
        .validate_cet_locktime()
        .map_err(|e| ContractError::InvalidOffer(e.to_string()))?;
    if offer.cet_locktime >= offer.refund_locktime {
        return Err(ContractError::InvalidOffer(
            "refund locktime must be after the CET locktime".to_string(),
        ));
    }
    // Zero CET locktime means no locktime at all, so it is valid beside a
    // refund locktime in either block-height or unix-timestamp units.
    let same_locktime_units = offer.cet_locktime == 0
        || (offer.cet_locktime < LOCK_TIME_THRESHOLD)
            == (offer.refund_locktime < LOCK_TIME_THRESHOLD);
    if !same_locktime_units {
        return Err(ContractError::InvalidOffer(
            "CET locktime and refund locktime must use the same units".to_string(),
        ));
    }
    if offer.change_serial_id == offer.fund_output_serial_id {
        return Err(ContractError::InvalidOffer(
            "change serial id must differ from fund output serial id".to_string(),
        ));
    }
    // A CET record the contract cannot carry is as much a reason to reject the
    // offer as a malformed descriptor, and is checked before any accept exists.
    let execution_infos = ddk_manager::contract::execution_contract_infos(&offer.contract_info)?;
    if execution_infos.is_empty() {
        return Err(ContractError::InvalidOffer(
            "contract does not contain execution information".to_string(),
        ));
    }
    validate_cet_records(&execution_infos, offer.get_total_collateral(), &offer.tlvs)?;
    Ok(execution_infos)
}

/// What the offering party's funding inputs must hold for `offer` to be
/// accepted by a party paid at `accept_payout_spk`.
///
/// `create_offer` cannot check this, because the fees depend on the accepting
/// party's payout script, which only the accept message carries. The result is
/// what [`accept_offer`](super::accept_offer) requires of the offer, so a coin
/// selector can be exact without building a transaction: it depends on the
/// offer's inputs and scripts, never on the values of its inputs. A payout
/// script override on the offer that pays the accepting party a longer script
/// is priced in. Price a candidate set of coins, and add coins until their
/// total reaches [`FundingRequirements::required`].
///
/// An accepting party can use the same call to check that an offer is funded
/// before it selects its own coins.
pub fn funding_requirements(
    offer: &OfferDlc,
    accept_payout_spk: &Script,
) -> Result<FundingRequirements, ContractError> {
    let params = dlc_party_params(
        offer.funding_pubkey,
        offer.payout_spk.clone(),
        offer.payout_serial_id,
        offer.change_spk.clone(),
        offer.change_serial_id,
        offer.offer_collateral,
        &offer.funding_inputs,
    )?;
    Ok(offer_funding_requirements(
        &params,
        accept_payout_spk.len(),
        &offer.tlvs,
        &offer.into(),
    )?)
}

/// Validates an incoming offer's structure, oracle announcements, and timeout policy.
///
/// `min_timeout_interval` and `max_timeout_interval` bound the distance between
/// the oracle event maturity and the offer's refund locktime, and are the
/// accepting party's local policy. `now_unix` is the accepting party's clock;
/// an offer whose closest oracle event has already matured is rejected.
pub fn validate_offer(
    offer: &OfferDlc,
    min_timeout_interval: u32,
    max_timeout_interval: u32,
    now_unix: u64,
) -> Result<(), ContractError> {
    validate_offer_terms(offer)?;
    offer
        .validate(
            &Secp256k1::verification_only(),
            min_timeout_interval,
            max_timeout_interval,
            now_unix,
        )
        .map_err(|e| ContractError::InvalidOffer(e.to_string()))?;
    Ok(())
}
