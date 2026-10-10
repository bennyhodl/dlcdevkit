//! Funding PSBT construction, validation, finalization, and witness extraction.
//!
//! The PSBT is the universal signing boundary for funding inputs: every
//! signing source (wallet, xpriv, descriptor, browser extension, HSM, or
//! hardware signer) signs the funding PSBT as either a BIP-174 Finalizer
//! (`final_script_witness`) or a BIP-174 Signer (`partial_sigs` for P2WPKH,
//! P2SH-P2WPKH, and 2-of-2 splice halves; `tap_key_sig` for Taproot key-path
//! spends), and the lifecycle functions extract wire [`FundingSignatures`]
//! from it. PSBTs never contain private key material.

use bitcoin::psbt::Psbt;
use bitcoin::script::PushBytesBuf;
use bitcoin::sighash::EcdsaSighashType;
use bitcoin::{ScriptBuf, Transaction, Witness};
use ddk_dlc::secp256k1_zkp::PublicKey;
use ddk_messages::{
    AcceptDlc, FundingInput, FundingSignature, FundingSignatures, OfferDlc, WitnessElement,
};

use super::context::{
    context_from_messages, decode_previous_transaction, funding_input_index,
    funding_input_position, party_funding_inputs, previous_output,
};
use super::error::ContractError;
use super::types::Party;

/// Builds the funding PSBT from the offer and accept messages.
///
/// The PSBT contains, for every funding input: the `witness_utxo` (for SegWit
/// inputs), the `non_witness_utxo` (the full previous transaction, which some
/// signers require), the redeem script for P2SH-wrapped inputs, and the
/// `SIGHASH_ALL` sighash type. A splice input also carries the previous
/// contract's 2-of-2 `witness_script`, so a PSBT signer holding one of its two
/// keys can produce that half of the signature. Input order follows ascending
/// funding input serial ids, matching the funding transaction.
pub fn create_funding_psbt(offer: &OfferDlc, accept: &AcceptDlc) -> Result<Psbt, ContractError> {
    let transactions = context_from_messages(offer, accept)?.transactions;
    build_funding_psbt(offer, &accept.funding_inputs, transactions.fund)
}

/// Builds the funding PSBT from an already rebuilt funding transaction.
///
/// Takes the accepting party's funding inputs rather than its message, so the
/// PSBT can be built while the accept message is being made.
pub(crate) fn build_funding_psbt(
    offer: &OfferDlc,
    accept_funding_inputs: &[FundingInput],
    mut funding_transaction: Transaction,
) -> Result<Psbt, ContractError> {
    // PSBT unsigned transactions must have empty script sigs; the P2SH-P2WPKH
    // redeem script push is restored by the input finalizer.
    for input in &mut funding_transaction.input {
        input.script_sig = ScriptBuf::new();
    }
    let mut psbt = Psbt::from_unsigned_tx(funding_transaction)
        .map_err(|e| ContractError::PsbtMismatch(format!("could not create PSBT: {e}")))?;

    for input in offer.funding_inputs.iter().chain(accept_funding_inputs) {
        let input_index =
            funding_input_position(offer, accept_funding_inputs, input.input_serial_id)?;
        let previous_transaction = decode_previous_transaction(input)?;
        let outpoint = psbt.unsigned_tx.input[input_index].previous_output;
        if outpoint.txid != previous_transaction.compute_txid()
            || outpoint.vout != input.prev_tx_vout
        {
            return Err(ContractError::InvalidFundingInput(format!(
                "funding input serial id {} does not match the funding transaction outpoint",
                input.input_serial_id
            )));
        }
        let prevout = previous_transaction
            .output
            .get(input.prev_tx_vout as usize)
            .ok_or_else(|| {
                ContractError::InvalidFundingInput(format!(
                    "previous output {} does not exist",
                    input.prev_tx_vout
                ))
            })?;

        let script_pubkey = &prevout.script_pubkey;
        if script_pubkey.is_p2sh() {
            if input.redeem_script.is_empty() {
                return Err(ContractError::InvalidFundingInput(format!(
                    "funding input serial id {} is P2SH but has no redeem script",
                    input.input_serial_id
                )));
            }
            if ScriptBuf::new_p2sh(&input.redeem_script.script_hash()) != *script_pubkey {
                return Err(ContractError::InvalidFundingInput(format!(
                    "funding input serial id {} redeem script does not match the script pubkey",
                    input.input_serial_id
                )));
            }
            psbt.inputs[input_index].redeem_script = Some(input.redeem_script.clone());
        } else if !input.redeem_script.is_empty() {
            return Err(ContractError::InvalidFundingInput(format!(
                "funding input serial id {} has a redeem script for a non-P2SH output",
                input.input_serial_id
            )));
        }

        let is_segwit = script_pubkey.is_witness_program()
            || (script_pubkey.is_p2sh() && input.redeem_script.is_witness_program());
        if is_segwit {
            psbt.inputs[input_index].witness_utxo = Some(prevout.clone());
        }
        // A wallet signer owns neither key of the 2-of-2, so it leaves the
        // input alone; the two halves are combined in `finalize_sign`.
        if let Some(dlc_input) = &input.dlc_input {
            psbt.inputs[input_index].witness_script = Some(ddk_dlc::make_funding_redeemscript(
                &dlc_input.local_fund_pubkey,
                &dlc_input.remote_fund_pubkey,
            ));
        }
        psbt.inputs[input_index].non_witness_utxo = Some(previous_transaction);
        psbt.inputs[input_index].sighash_type = Some(EcdsaSighashType::All.into());
    }

    Ok(psbt)
}

/// Verifies that a PSBT spends exactly the rebuilt funding transaction.
pub(crate) fn ensure_psbt_matches_funding_transaction(
    psbt: &Psbt,
    funding_transaction: &Transaction,
) -> Result<(), ContractError> {
    let mut expected = funding_transaction.clone();
    for input in &mut expected.input {
        input.script_sig = ScriptBuf::new();
    }
    if psbt.unsigned_tx != expected {
        return Err(ContractError::PsbtMismatch(
            "PSBT unsigned transaction does not match the funding transaction rebuilt from the \
             offer and accept messages"
                .to_string(),
        ));
    }
    if psbt.inputs.len() != expected.input.len() {
        return Err(ContractError::PsbtMismatch(format!(
            "PSBT has {} inputs but the funding transaction has {}",
            psbt.inputs.len(),
            expected.input.len()
        )));
    }
    Ok(())
}

/// Rebuilds the funding transaction from the messages and verifies the PSBT
/// against it.
pub(crate) fn ensure_matching_psbt(
    offer: &OfferDlc,
    accept: &AcceptDlc,
    psbt: &Psbt,
) -> Result<(), ContractError> {
    let transactions = context_from_messages(offer, accept)?.transactions;
    ensure_psbt_matches_funding_transaction(psbt, &transactions.fund)
}

/// Extracts one party's funding signatures from a PSBT, in message order.
///
/// A wallet input contributes its `final_script_witness` when finalized, or is
/// finalized here from a BIP-174 Signer's `partial_sigs` (P2WPKH /
/// P2SH-P2WPKH) or `tap_key_sig` (Taproot key-path) using the prevout and
/// redeem script carried by the wire message — so stripped hardware PSBTs that
/// omit `witness_utxo` and `non_witness_utxo` work identically to full PSBTs.
/// A splice input, which only the offering party contributes, cannot be
/// finalized by one party: it contributes the party's half of the 2-of-2, the
/// partial signature by the input's local funding key, as the one witness
/// element the sign message carries for it. The PSBT must already be verified
/// against the rebuilt funding transaction.
pub(crate) fn extract_funding_signatures(
    offer: &OfferDlc,
    accept: &AcceptDlc,
    party: Party,
    psbt: &Psbt,
) -> Result<FundingSignatures, ContractError> {
    let funding_signatures = party_funding_inputs(offer, accept, party)
        .iter()
        .map(|input| {
            let input_index = funding_input_index(offer, accept, input.input_serial_id)?;
            let witness = match &input.dlc_input {
                Some(dlc_input) => Witness::from_slice(&[required_splice_signature(
                    psbt,
                    input_index,
                    &dlc_input.local_fund_pubkey,
                )?]),
                None => extract_wallet_witness(input, &psbt.inputs[input_index], input_index)?,
            };
            Ok(funding_signature_from_witness(witness))
        })
        .collect::<Result<Vec<_>, ContractError>>()?;

    Ok(FundingSignatures { funding_signatures })
}

/// Returns `true` when `psbt_input` carries any wallet-input signature data
/// (`final_script_witness`, `partial_sigs`, or `tap_key_sig`).
pub(crate) fn has_wallet_signature(psbt_input: &bitcoin::psbt::Input) -> bool {
    psbt_input
        .final_script_witness
        .as_ref()
        .is_some_and(|witness| !witness.is_empty())
        || !psbt_input.partial_sigs.is_empty()
        || psbt_input.tap_key_sig.is_some()
}

/// Finds the matching P2WPKH `(public_key, signature)` in `psbt_input.partial_sigs`
/// for `witness_script_pubkey` and constructs its finalized witness `[sig, pubkey]`.
fn p2wpkh_witness_from_partial_sigs(
    psbt_input: &bitcoin::psbt::Input,
    witness_script_pubkey: &ScriptBuf,
) -> Option<Witness> {
    let (public_key, signature) =
        psbt_input
            .partial_sigs
            .iter()
            .find_map(|(public_key, signature)| {
                public_key
                    .wpubkey_hash()
                    .ok()
                    .filter(|hash| ScriptBuf::new_p2wpkh(hash) == *witness_script_pubkey)
                    .map(|_| (*public_key, *signature))
            })?;
    Some(Witness::from_slice(&[
        signature.to_vec(),
        public_key.to_bytes(),
    ]))
}

/// Extracts or finalizes a wallet input's witness from a PSBT input.
///
/// Prefers `final_script_witness` when present (BIP-174 Finalizer). Otherwise
/// builds the witness from `partial_sigs` (native or P2SH-wrapped P2WPKH) or
/// `tap_key_sig` (Taproot key-path), reading the spent script from `input`
/// rather than `psbt_input.witness_utxo` so stripped PSBTs are accepted.
pub(crate) fn extract_wallet_witness(
    input: &FundingInput,
    psbt_input: &bitcoin::psbt::Input,
    input_index: usize,
) -> Result<Witness, ContractError> {
    if let Some(witness) = psbt_input
        .final_script_witness
        .as_ref()
        .filter(|witness| !witness.is_empty())
    {
        return Ok(witness.clone());
    }

    if !has_wallet_signature(psbt_input) {
        return Err(ContractError::MissingFinalizedInput { input_index });
    }

    let (_, prevout) = previous_output(input)?;
    let program = if input.redeem_script.is_empty() {
        &prevout.script_pubkey
    } else if input.redeem_script.to_p2sh() == prevout.script_pubkey {
        &input.redeem_script
    } else {
        return Err(ContractError::InvalidFundingInput(format!(
            "funding input serial id {} redeem script does not match its previous output",
            input.input_serial_id
        )));
    };

    if program.is_p2wpkh() {
        return p2wpkh_witness_from_partial_sigs(psbt_input, program).ok_or_else(|| {
            ContractError::InvalidSignature(format!(
                "PSBT input {input_index} does not have a partial signature matching its script"
            ))
        });
    }

    if program.is_p2tr() && input.redeem_script.is_empty() {
        let tap_sig = psbt_input.tap_key_sig.ok_or_else(|| {
            ContractError::InvalidSignature(format!(
                "Taproot PSBT input {input_index} has no tap_key_sig"
            ))
        })?;
        return Ok(Witness::from_slice(&[tap_sig.to_vec()]));
    }

    Err(ContractError::UnsupportedScriptType { input_index })
}

/// Writes a verified wallet witness onto a funding PSBT input, preserving its
/// UTXO metadata and setting `final_script_sig` for P2SH-wrapped inputs.
pub(crate) fn apply_verified_wallet_witness(
    input: &FundingInput,
    psbt_input: &mut bitcoin::psbt::Input,
    witness: Witness,
    input_index: usize,
) -> Result<(), ContractError> {
    psbt_input.final_script_witness = Some(witness);
    if !input.redeem_script.is_empty() {
        let push =
            PushBytesBuf::try_from(input.redeem_script.as_bytes().to_vec()).map_err(|_| {
                ContractError::InvalidFundingInput(format!(
                    "PSBT input {input_index} redeem script is too long"
                ))
            })?;
        psbt_input.final_script_sig = Some(ScriptBuf::builder().push_slice(push).into_script());
    }
    Ok(())
}

/// One half of a splice input's 2-of-2 signature: the partial signature
/// `funding_pubkey` left on the input, or `None` when it left none. Verifying
/// it is the caller's job.
pub(crate) fn splice_signature(
    psbt: &Psbt,
    input_index: usize,
    funding_pubkey: &PublicKey,
) -> Option<bitcoin::ecdsa::Signature> {
    psbt.inputs[input_index]
        .partial_sigs
        .get(&bitcoin::PublicKey::new(*funding_pubkey))
        .copied()
}

/// [`splice_signature`] as a serialized DER signature + sighash byte, which
/// must be there.
pub(crate) fn required_splice_signature(
    psbt: &Psbt,
    input_index: usize,
    funding_pubkey: &PublicKey,
) -> Result<Vec<u8>, ContractError> {
    splice_signature(psbt, input_index, funding_pubkey)
        .map(|signature| signature.to_vec())
        .ok_or_else(|| {
            ContractError::InvalidSignature(format!(
                "splice input {input_index} has no signature by {funding_pubkey}"
            ))
        })
}

/// Finalizes a signed P2WPKH or P2SH-P2WPKH PSBT input.
///
/// Looks for a partial signature matching the input's script and converts it
/// into a finalized witness. Other script types return
/// [`ContractError::UnsupportedScriptType`].
pub(crate) fn finalize_segwit_input(
    psbt: &mut Psbt,
    input_index: usize,
) -> Result<(), ContractError> {
    let input = psbt.inputs.get_mut(input_index).ok_or_else(|| {
        ContractError::PsbtMismatch(format!("PSBT input {input_index} does not exist"))
    })?;
    if input.final_script_witness.is_some() {
        return Ok(());
    }

    let script_pubkey = input
        .witness_utxo
        .as_ref()
        .ok_or_else(|| {
            ContractError::PsbtMismatch(format!(
                "PSBT input {input_index} is missing its witness UTXO"
            ))
        })?
        .script_pubkey
        .clone();

    // Resolve the P2WPKH program, whether native or P2SH-wrapped.
    let (witness_script_pubkey, redeem_script) = if script_pubkey.is_p2wpkh() {
        (script_pubkey, None)
    } else if script_pubkey.is_p2sh() {
        let redeem_script = input.redeem_script.clone().ok_or_else(|| {
            ContractError::PsbtMismatch(format!(
                "PSBT input {input_index} is P2SH but has no redeem script"
            ))
        })?;
        if !redeem_script.is_p2wpkh() {
            return Err(ContractError::UnsupportedScriptType { input_index });
        }
        (redeem_script.clone(), Some(redeem_script))
    } else {
        return Err(ContractError::UnsupportedScriptType { input_index });
    };

    let witness =
        p2wpkh_witness_from_partial_sigs(input, &witness_script_pubkey).ok_or_else(|| {
            ContractError::InvalidFundingInput(format!(
                "PSBT input {input_index} does not have a signature matching its script"
            ))
        })?;

    input.final_script_witness = Some(witness);
    if let Some(redeem_script) = redeem_script {
        let push = PushBytesBuf::try_from(redeem_script.into_bytes()).map_err(|_| {
            ContractError::InvalidFundingInput(format!(
                "PSBT input {input_index} redeem script is too long"
            ))
        })?;
        input.final_script_sig = Some(ScriptBuf::builder().push_slice(push).into_script());
    }
    input.partial_sigs.clear();
    Ok(())
}

/// Converts a Bitcoin witness into a wire funding signature.
pub(crate) fn funding_signature_from_witness(witness: Witness) -> FundingSignature {
    FundingSignature {
        witness_elements: witness
            .iter()
            .map(|element| WitnessElement {
                witness: element.to_vec(),
            })
            .collect(),
    }
}
