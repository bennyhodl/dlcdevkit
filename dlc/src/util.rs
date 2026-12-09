//! Utility functions not uniquely related to DLC

use bitcoin::script::PushBytesBuf;
use bitcoin::sighash::SighashCache;
use bitcoin::PubkeyHash;
use bitcoin::{sighash::EcdsaSighashType, Script, Transaction, TxOut};
use bitcoin::{Amount, ScriptBuf, Sequence, Witness};
use core::convert::TryFrom;
use secp256k1_zkp::{ecdsa::Signature, Message, PublicKey, Secp256k1, SecretKey, Signing};

use crate::Error;

// Setting the nSequence for every input of a transaction to this value disables
// both RBF and nLockTime usage.
pub(crate) const DISABLE_LOCKTIME: Sequence = Sequence(0xffffffff);
// Setting the nSequence for every input of a transaction to this value disables
// RBF but enables nLockTime usage.
pub(crate) const ENABLE_LOCKTIME: Sequence = Sequence(0xfffffffe);

/// Get a BIP143 (https://github.com/bitcoin/bips/blob/master/bip-0143.mediawiki)
/// signature hash with sighash all flag for a segwit transaction input as
/// a Message instance
pub fn get_sig_hash_msg(
    tx: &Transaction,
    input_index: usize,
    script_pubkey: &Script,
    value: Amount,
) -> Result<Message, Error> {
    let sig_hash = SighashCache::new(tx).p2wsh_signature_hash(
        input_index,
        script_pubkey,
        value,
        EcdsaSighashType::All,
    )?;

    Ok(Message::from_digest_slice(sig_hash.as_ref()).unwrap())
}

/// Convert a raw signature to DER encoded and append the sighash type, to use
/// a signature in a signature script
pub fn finalize_sig(sig: &Signature, sig_hash_type: EcdsaSighashType) -> Vec<u8> {
    [
        sig.serialize_der().as_ref(),
        &[sig_hash_type.to_u32() as u8],
    ]
    .concat()
}

/// Generate a signature for a given transaction input using the given secret key.
pub fn get_raw_sig_for_tx_input<C: Signing>(
    secp: &Secp256k1<C>,
    tx: &Transaction,
    input_index: usize,
    script_pubkey: &Script,
    value: Amount,
    sk: &SecretKey,
) -> Result<Signature, Error> {
    let sig_hash_msg = get_sig_hash_msg(tx, input_index, script_pubkey, value)?;
    Ok(secp.sign_ecdsa_low_r(&sig_hash_msg, sk))
}

/// Returns a DER encoded signature with appended sighash for the specified input
/// in the provided transaction (assumes a segwit input)
pub fn get_sig_for_tx_input<C: Signing>(
    secp: &Secp256k1<C>,
    tx: &Transaction,
    input_index: usize,
    script_pubkey: &Script,
    value: Amount,
    sig_hash_type: EcdsaSighashType,
    sk: &SecretKey,
) -> Result<Vec<u8>, Error> {
    let sig = get_raw_sig_for_tx_input(secp, tx, input_index, script_pubkey, value, sk)?;
    Ok(finalize_sig(&sig, sig_hash_type))
}

/// Returns a DER encoded signature with apended sighash for the specified P2WPKH input.
pub fn get_sig_for_p2wpkh_input<C: Signing>(
    secp: &Secp256k1<C>,
    sk: &SecretKey,
    tx: &Transaction,
    input_index: usize,
    value: Amount,
    sig_hash_type: EcdsaSighashType,
) -> Result<Vec<u8>, Error> {
    let script_pubkey = get_pkh_script_pubkey_from_sk(secp, sk);
    get_sig_for_tx_input(
        secp,
        tx,
        input_index,
        &script_pubkey,
        value,
        sig_hash_type,
        sk,
    )
}

/// Returns the fee for the given weight at given fee rate.
pub fn weight_to_fee(weight: usize, fee_rate: u64) -> Result<Amount, Error> {
    let amount = (f64::ceil((weight as f64) / 4.0) as u64)
        .checked_mul(fee_rate)
        .ok_or(Error::InvalidArgument(format!(
            "Checked multiplication failed: weight={} fee_rate={}",
            weight, fee_rate
        )))?;
    Ok(Amount::from_sat(amount))
}

/// Return the common base fee for a DLC for the given fee rate.
pub fn get_common_fee(fee_rate: u64) -> Result<Amount, Error> {
    let base_weight = crate::FUND_TX_BASE_WEIGHT + crate::CET_BASE_WEIGHT;
    weight_to_fee(base_weight, fee_rate)
}

fn get_pkh_script_pubkey_from_sk<C: Signing>(secp: &Secp256k1<C>, sk: &SecretKey) -> ScriptBuf {
    use bitcoin::hashes::*;
    let pk = bitcoin::PublicKey {
        compressed: true,
        inner: PublicKey::from_secret_key(secp, sk),
    };
    let mut hash_engine = PubkeyHash::engine();

    pk.write_into(&mut hash_engine)
        .expect("Error writing hash.");
    let pk = PubkeyHash::from_engine(hash_engine);

    ScriptBuf::new_p2pkh(&pk)
}

/// Create a signature for a p2wpkh transaction input using the provided secret key
/// and places the signature and associated public key on the witness stack.
pub fn sign_p2wpkh_input<C: Signing>(
    secp: &Secp256k1<C>,
    sk: &SecretKey,
    tx: &mut Transaction,
    input_index: usize,
    sig_hash_type: EcdsaSighashType,
    value: Amount,
) -> Result<(), Error> {
    tx.input[input_index].witness =
        get_witness_for_p2wpkh_input(secp, sk, tx, input_index, sig_hash_type, value)?;
    Ok(())
}

/// Generates the witness data for a P2WPKH input using the provided secret key.
pub fn get_witness_for_p2wpkh_input<C: Signing>(
    secp: &Secp256k1<C>,
    sk: &SecretKey,
    tx: &Transaction,
    input_index: usize,
    sig_hash_type: EcdsaSighashType,
    value: Amount,
) -> Result<Witness, Error> {
    let full_sig = get_sig_for_p2wpkh_input(secp, sk, tx, input_index, value, sig_hash_type)?;
    Ok(Witness::from_slice(&[
        full_sig,
        PublicKey::from_secret_key(secp, sk).serialize().to_vec(),
    ]))
}

/// Generates a signature for a given p2wsh transaction input using the given secret
/// key and info, and places the generated and provided signatures on the input's
/// witness stack, ordering the signatures based on the ordering of the associated
/// public keys.
#[allow(clippy::too_many_arguments)]
pub fn sign_multi_sig_input<C: Signing>(
    secp: &Secp256k1<C>,
    transaction: &mut Transaction,
    other_sig: &Signature,
    other_pk: &PublicKey,
    sk: &SecretKey,
    script_pubkey: &Script,
    input_value: Amount,
    input_index: usize,
) -> Result<(), Error> {
    let own_sig = get_raw_sig_for_tx_input(
        secp,
        transaction,
        input_index,
        script_pubkey,
        input_value,
        sk,
    )?;
    let own_pk = PublicKey::from_secret_key(secp, sk);
    transaction.input[input_index].witness =
        multisig_witness(script_pubkey, (own_pk, own_sig), (*other_pk, *other_sig));
    Ok(())
}

/// Builds the witness that spends a 2-of-2 multisig output, such as a DLC
/// funding output, from both parties' signatures.
///
/// `OP_CHECKMULTISIG` expects the signatures in the order of the keys in
/// `script`, and [`make_funding_redeemscript`](crate::make_funding_redeemscript)
/// orders the keys ascending, so the signatures are placed by ascending public
/// key whichever order the two pairs are passed in. Every DLC spend of a
/// funding output commits to the whole transaction, so both signatures are
/// encoded with `SIGHASH_ALL`.
pub fn multisig_witness(
    script: &Script,
    a: (PublicKey, Signature),
    b: (PublicKey, Signature),
) -> Witness {
    let ((_, first), (_, second)) = if a.0 <= b.0 { (a, b) } else { (b, a) };
    Witness::from_slice(&[
        Vec::new(),
        finalize_sig(&first, EcdsaSighashType::All),
        finalize_sig(&second, EcdsaSighashType::All),
        script.to_bytes(),
    ])
}

/// Parses a signature witness element, a DER signature followed by its
/// sighash byte, and requires that byte to be `SIGHASH_ALL`.
///
/// DDK checks signatures against the `SIGHASH_ALL` digest. An element with any
/// other sighash byte would pass that check here and then fail on chain, or
/// commit to less than the whole transaction.
pub(crate) fn sighash_all_signature(element: &[u8]) -> Result<Signature, Error> {
    let signature = bitcoin::ecdsa::Signature::from_slice(element).map_err(|e| {
        Error::InvalidArgument(format!(
            "not a DER signature followed by a sighash byte: {e}"
        ))
    })?;
    if signature.sighash_type != EcdsaSighashType::All {
        return Err(Error::InvalidArgument(format!(
            "signature uses {}, SIGHASH_ALL is required",
            signature.sighash_type
        )));
    }
    Ok(signature.signature)
}

/// Transforms a redeem script for a p2sh-p2w* output to a script signature.
///
/// Spending a P2SH output requires the script signature to be a single push
/// of the redeem script. An empty redeem script (a native SegWit input)
/// yields an empty script signature.
pub(crate) fn redeem_script_to_script_sig(redeem: &Script) -> Result<ScriptBuf, Error> {
    if redeem.is_empty() {
        return Ok(ScriptBuf::new());
    }
    let push = PushBytesBuf::try_from(redeem.to_bytes()).map_err(|_| {
        Error::InvalidArgument(format!(
            "redeem script of {} bytes is too long to push",
            redeem.len()
        ))
    })?;
    Ok(ScriptBuf::builder().push_slice(push).into_script())
}

/// Sorts the given inputs in following the order of the ids.
pub fn order_by_serial_ids<T>(inputs: Vec<T>, ids: &[u64]) -> Vec<T> {
    debug_assert!(inputs.len() == ids.len());
    let mut combined: Vec<(&u64, T)> = ids.iter().zip(inputs).collect();
    combined.sort_by(|a, b| a.0.partial_cmp(b.0).unwrap());
    combined.into_iter().map(|x| x.1).collect()
}

/// Get the vout and TxOut of the first output with a matching `script_pubkey`
/// if any.
pub fn get_output_for_script_pubkey<'a>(
    tx: &'a Transaction,
    script_pubkey: &Script,
) -> Option<(usize, &'a TxOut)> {
    tx.output
        .iter()
        .enumerate()
        .find(|(_, x)| &x.script_pubkey == script_pubkey)
}

/// Filters the outputs that have a value lower than the given `dust_limit`.
pub fn discard_dust(txs: Vec<TxOut>, dust_limit: Amount) -> Vec<TxOut> {
    txs.into_iter().filter(|x| x.value >= dust_limit).collect()
}

pub(crate) fn get_sequence(lock_time: u32) -> Sequence {
    if lock_time == 0 {
        DISABLE_LOCKTIME
    } else {
        ENABLE_LOCKTIME
    }
}

/// Validate that the fee rate is not too high
pub fn validate_fee_rate(fee_rate_per_vb: u64) -> Result<(), Error> {
    if fee_rate_per_vb > 25 * 250 {
        return Err(Error::InvalidArgument(format!(
            "Fee rate is too high. fee_rate_per_vb={}",
            fee_rate_per_vb
        )));
    }

    Ok(())
}

/// Validate the offering party's collateral against the contract's total.
///
/// The offering party cannot lock more than the whole contract. The total must
/// reach the dust limit, or the funding transaction drops its funding output
/// and there is no contract to spend. A non-zero offer collateral must reach
/// it too, or the offering party's share of the refund is dust.
///
/// Zero offer collateral is allowed so the accepting party can fund the
/// contract alone, although the specification asks the offering party for at
/// least 1000 sats.
pub fn validate_collateral(
    offer_collateral: Amount,
    total_collateral: Amount,
) -> Result<(), Error> {
    if offer_collateral > total_collateral {
        return Err(Error::InvalidArgument(format!(
            "offer collateral {offer_collateral} exceeds total collateral {total_collateral}"
        )));
    }
    if total_collateral < crate::DUST_LIMIT {
        return Err(Error::InvalidArgument(format!(
            "total collateral {total_collateral} is below the dust limit {}",
            crate::DUST_LIMIT
        )));
    }
    if offer_collateral > Amount::ZERO && offer_collateral < crate::DUST_LIMIT {
        return Err(Error::InvalidArgument(format!(
            "non-zero offer collateral {offer_collateral} is below the dust limit {}",
            crate::DUST_LIMIT
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use bitcoin::WPubkeyHash;

    #[test]
    fn multisig_witness_orders_signatures_by_public_key() {
        let secp = Secp256k1::new();
        let [a, b] = [1u8, 2].map(|byte| {
            let secret_key = SecretKey::from_slice(&[byte; 32]).unwrap();
            (
                PublicKey::from_secret_key(&secp, &secret_key),
                secp.sign_ecdsa(&Message::from_digest([7; 32]), &secret_key),
            )
        });
        let script = crate::make_funding_redeemscript(&a.0, &b.0);

        let witness = multisig_witness(&script, a, b);
        assert_eq!(witness, multisig_witness(&script, b, a));
        let lower = if a.0 < b.0 { a } else { b };
        assert_eq!(
            witness.nth(1).unwrap(),
            finalize_sig(&lower.1, EcdsaSighashType::All).as_slice()
        );
    }

    #[test]
    fn empty_redeem_script_gives_an_empty_script_sig() {
        let script_sig = redeem_script_to_script_sig(&ScriptBuf::new()).unwrap();
        assert!(script_sig.is_empty());
    }

    #[test]
    fn p2sh_p2wpkh_redeem_script_is_pushed_whole() {
        // A P2SH-P2WPKH redeem script is the 22-byte witness program itself,
        // which is not a valid witness program length for a top-level push.
        let redeem = ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([7u8; 20]));
        assert_eq!(redeem.len(), 22);

        let script_sig = redeem_script_to_script_sig(&redeem).unwrap();
        let mut expected = vec![22u8];
        expected.extend_from_slice(redeem.as_bytes());
        assert_eq!(script_sig.as_bytes(), expected.as_slice());
    }

    #[test]
    fn p2sh_p2wsh_redeem_script_is_pushed_whole() {
        let redeem = ScriptBuf::new_p2wsh(&bitcoin::WScriptHash::from_byte_array([9u8; 32]));
        assert_eq!(redeem.len(), 34);

        let script_sig = redeem_script_to_script_sig(&redeem).unwrap();
        let mut expected = vec![34u8];
        expected.extend_from_slice(redeem.as_bytes());
        assert_eq!(script_sig.as_bytes(), expected.as_slice());
    }
}
