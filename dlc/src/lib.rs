//! # Rust DLC Library
//! Library for creating, signing and verifying transactions for the
//! Discreet Log Contract protocol.
//!

// Coding conventions
#![deny(non_upper_case_globals)]
#![deny(non_camel_case_types)]
#![deny(non_snake_case)]
#![deny(unused_mut)]
#![deny(dead_code)]
#![deny(unused_imports)]
#![deny(missing_docs)]

#[cfg(not(feature = "std"))]
extern crate alloc;
extern crate bitcoin;
extern crate core;
extern crate miniscript;
extern crate secp256k1_sys;
pub extern crate secp256k1_zkp;
#[cfg(feature = "use-serde")]
extern crate serde;

use bitcoin::hashes::Hash;
use bitcoin::secp256k1::Scalar;
use bitcoin::sighash::{EcdsaSighashType, Prevouts, SighashCache, TapSighashType};
use bitcoin::transaction::Version;
use bitcoin::Amount;
use bitcoin::{
    absolute::LockTime,
    blockdata::{
        opcodes,
        script::{Builder, Script, ScriptBuf},
        transaction::{OutPoint, Transaction, TxIn, TxOut},
    },
    Sequence, Witness,
};
use secp256k1_zkp::schnorr::Signature as SchnorrSignature;
use secp256k1_zkp::{
    ecdsa::Signature, EcdsaAdaptorSignature, Message, PublicKey, Secp256k1, SecretKey,
    Verification, XOnlyPublicKey,
};
#[cfg(feature = "use-serde")]
use serde::{Deserialize, Serialize};
use std::fmt;

// use crate::dlc_input::calculate_total_dlc_input_amount;

pub mod dlc_input;
pub mod secp_utils;
pub mod util;

/// Minimum value that can be included in a transaction output. Under this value,
/// outputs are discarded
/// See: https://github.com/discreetlogcontracts/dlcspecs/blob/master/Transactions.md#change-outputs
pub const DUST_LIMIT: Amount = Amount::from_sat(1000);

/// Bit 0 of `contract_flags`: redirect all refund proceeds to the accepter.
pub const REFUND_TO_ACCEPTER_FLAG: u8 = 0x01;

/// The transaction version
/// See: https://github.com/discreetlogcontracts/dlcspecs/blob/master/Transactions.md#funding-transaction
const TX_VERSION: Version = Version::TWO;

/// The base weight of a fund transaction
/// See: https://github.com/discreetlogcontracts/dlcspecs/blob/master/Transactions.md#fees
const FUND_TX_BASE_WEIGHT: usize = 214;

/// The weight of a CET excluding payout outputs
/// See: https://github.com/discreetlogcontracts/dlcspecs/blob/master/Transactions.md#fees
const CET_BASE_WEIGHT: usize = 500;

/// The base weight of a transaction input computed as: (outpoint(36) + sequence(4) + scriptPubKeySize(1)) * 4
/// See: <https://github.com/discreetlogcontracts/dlcspecs/blob/master/Transactions.md#fees>
const TX_INPUT_BASE_WEIGHT: usize = 164;

/// The witness size of a P2WPKH input
/// See: <https://github.com/discreetlogcontracts/dlcspecs/blob/master/Transactions.md#fees>
pub const P2WPKH_WITNESS_SIZE: usize = 108;

macro_rules! checked_add {
    ($a: expr, $b: expr) => {
        $a.checked_add($b).ok_or(Error::InvalidArgument(format!(
            "Checked add failed: {} + {}",
            $a, $b
        )))
    };
    ($a: expr, $b: expr, $c: expr) => {
        checked_add!(checked_add!($a, $b)?, $c)
    };
    ($a: expr, $b: expr, $c: expr, $d: expr) => {
        checked_add!(checked_add!($a, $b, $c)?, $d)
    };
}

/// Represents the payouts for a unique contract outcome. Offer party represents
/// the initiator of the contract while accept party represents the party
/// accepting the contract.
#[derive(Eq, PartialEq, Debug, Clone)]
#[cfg_attr(feature = "use-serde", derive(Serialize, Deserialize))]
pub struct Payout {
    /// Payout for the offering party
    pub offer: Amount,
    /// Payout for the accepting party
    pub accept: Amount,
}

#[derive(Eq, PartialEq, Debug, Clone)]
/// Representation of a set of contiguous outcomes that share a single payout.
pub struct RangePayout {
    /// The start of the range
    pub start: usize,
    /// The number of outcomes in the range
    pub count: usize,
    /// The payout associated with all outcomes
    pub payout: Payout,
}

/// Representation of a payout for an enumeration outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "use-serde", derive(Serialize, Deserialize))]
pub struct EnumerationPayout {
    /// The outcome value (prior to hashing)
    pub outcome: String,
    /// The corresponding payout
    pub payout: Payout,
}

/// How CET fees are split between the parties.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FeeRule {
    /// A party that funds the whole contract also pays the CET fee for the
    /// counterparty's payout output.
    #[default]
    CounterpartyPayout,
    /// Each party pays the CET fee for its own payout output only.
    OwnPayoutOnly,
}

/// Contains the necessary transactions for establishing a DLC
#[derive(Clone)]
#[cfg_attr(feature = "use-serde", derive(Serialize, Deserialize))]
pub struct DlcTransactions {
    /// The fund transaction locking both parties collaterals
    pub fund: Transaction,
    /// The contract execution transactions for closing the contract on a
    /// certain outcome
    pub cets: Vec<Transaction>,
    /// The refund transaction for returning the collateral for each party in
    /// case of an oracle misbehavior
    pub refund: Transaction,

    /// The raw witness script of the fund output. This is not the script
    /// pubkey of the fund output. To get the script pubkey, use
    /// [`DlcTransactions::funding_script_pubkey`], which applies the P2WSH
    /// wrapping.
    #[cfg_attr(feature = "use-serde", serde(alias = "funding_script_pubkey"))]
    pub funding_witness_script: ScriptBuf,

    /// Pending cooperative close offers.
    pub pending_close_txs: Vec<Transaction>,
}

impl DlcTransactions {
    /// Get the script pubkey of the fund output in the fund transaction.
    /// This is the P2WSH wrapping of [`DlcTransactions::funding_witness_script`].
    pub fn funding_script_pubkey(&self) -> ScriptBuf {
        self.funding_witness_script.to_p2wsh()
    }

    /// Get the fund output in the fund transaction
    pub fn get_fund_output(&self) -> &TxOut {
        util::get_output_for_script_pubkey(&self.fund, &self.funding_script_pubkey())
            .unwrap()
            .1
    }

    /// Get the fund output in the fund transaction
    pub fn get_fund_output_index(&self) -> usize {
        util::get_output_for_script_pubkey(&self.fund, &self.funding_script_pubkey())
            .unwrap()
            .0
    }

    /// Get the outpoint for the fund output in the fund transaction
    pub fn get_fund_outpoint(&self) -> OutPoint {
        OutPoint {
            txid: self.fund.compute_txid(),
            vout: self.get_fund_output_index() as u32,
        }
    }
}

/// Contains info about a utxo used for funding a DLC contract
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "use-serde",
    derive(Serialize, Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct TxInputInfo {
    /// The outpoint for the utxo
    pub outpoint: OutPoint,
    /// The maximum witness length
    pub max_witness_len: usize,
    /// The redeem script
    pub redeem_script: ScriptBuf,
    /// The serial id for the input that will be used for ordering inputs of
    /// the fund transaction
    pub serial_id: u64,
}

/// Structure containing oracle information for a single event.
#[derive(Clone, Debug)]
pub struct OracleInfo {
    /// The public key of the oracle.
    pub public_key: XOnlyPublicKey,
    /// The nonces that the oracle will use to attest to the event.
    pub nonces: Vec<XOnlyPublicKey>,
}

/// An error code.
#[derive(Debug)]
pub enum Error {
    /// Secp256k1 error
    Secp256k1(secp256k1_zkp::Error),
    /// An error while computing a p2wpkh signature hash
    P2wpkh(bitcoin::sighash::P2wpkhError),
    /// An invalid argument was provided
    InvalidArgument(String),
    /// An error occurred in miniscript
    Miniscript(miniscript::Error),
    /// Error attempting to do an out of bounds access on the transaction inputs vector.
    InputsIndex(bitcoin::transaction::InputsIndexError),
    /// A funding witness spends a script type that
    /// [`verify_funding_witness`] cannot check. The witness is neither valid
    /// nor invalid as far as this crate can tell.
    UnsupportedScriptType,
    /// A funding witness is longer than the `max_witness_len` its input
    /// declared, which the funding transaction's fee was computed from.
    WitnessTooLong {
        /// The serialized size of the witness.
        witness_len: usize,
        /// The size the input declared.
        max_witness_len: usize,
    },
    /// A party's inputs hold less than its collateral plus its share of the
    /// fees. See [`PartyParams::funding_requirements`].
    InsufficientFunds {
        /// The input total the party needs.
        required: Amount,
        /// The input total the party has.
        available: Amount,
    },
}

impl From<secp256k1_zkp::Error> for Error {
    fn from(error: secp256k1_zkp::Error) -> Error {
        Error::Secp256k1(error)
    }
}

impl From<secp256k1_zkp::UpstreamError> for Error {
    fn from(error: secp256k1_zkp::UpstreamError) -> Error {
        Error::Secp256k1(secp256k1_zkp::Error::Upstream(error))
    }
}

impl From<bitcoin::sighash::P2wpkhError> for Error {
    fn from(error: bitcoin::sighash::P2wpkhError) -> Error {
        Error::P2wpkh(error)
    }
}

impl From<bitcoin::transaction::InputsIndexError> for Error {
    fn from(error: bitcoin::transaction::InputsIndexError) -> Error {
        Error::InputsIndex(error)
    }
}

impl From<miniscript::Error> for Error {
    fn from(error: miniscript::Error) -> Error {
        Error::Miniscript(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Error::Secp256k1(ref e) => write!(f, "Secp256k1 error: {e}"),
            Error::InvalidArgument(ref e) => write!(f, "Invalid argument: {e}"),
            Error::P2wpkh(ref e) => write!(f, "Error while computing p2wpkh sighash: {e}"),
            Error::InputsIndex(ref e) => write!(f, "Error ordering inputs: {e}"),
            Error::Miniscript(_) => write!(f, "Error within miniscript"),
            Error::UnsupportedScriptType => {
                write!(
                    f,
                    "The witness spends a script type that cannot be verified"
                )
            }
            Error::WitnessTooLong {
                witness_len,
                max_witness_len,
            } => write!(
                f,
                "The witness is {witness_len} bytes, over the declared maximum of {max_witness_len}"
            ),
            Error::InsufficientFunds {
                required,
                available,
            } => write!(
                f,
                "Insufficient funds: the inputs hold {available} but {required} is required"
            ),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Secp256k1(e) => Some(e),
            Error::P2wpkh(e) => Some(e),
            Error::InputsIndex(e) => Some(e),
            Error::InvalidArgument(_) => None,
            Error::Miniscript(e) => Some(e),
            Error::UnsupportedScriptType
            | Error::WitnessTooLong { .. }
            | Error::InsufficientFunds { .. } => None,
        }
    }
}

/// What one party's inputs must hold to fund its side of a contract, and the
/// fees that side pays. See [`PartyParams::funding_requirements`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FundingRequirements {
    /// The input total that exactly funds this party: its collateral plus
    /// `fund_fee`, `cet_fee` and any extra fee.
    pub required: Amount,
    /// This party's share of the funding transaction fee.
    pub fund_fee: Amount,
    /// This party's share of the CET or refund transaction fee. The funding
    /// output carries it until the contract settles.
    pub cet_fee: Amount,
}

impl FundingRequirements {
    /// The change left from `available` input funds once this share is paid.
    ///
    /// Fails with [`Error::InsufficientFunds`] when `available` is below
    /// [`FundingRequirements::required`].
    pub fn change(&self, available: Amount) -> Result<Amount, Error> {
        available
            .checked_sub(self.required)
            .ok_or(Error::InsufficientFunds {
                required: self.required,
                available,
            })
    }
}

/// Contains the parameters required for creating DLC transactions for a single
/// party. Specifically these are the common fields between Offer and Accept
/// messages.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "use-serde",
    derive(Serialize, Deserialize),
    serde(rename_all = "camelCase")
)]
pub struct PartyParams {
    /// The public key for the fund multisig script
    pub fund_pubkey: PublicKey,
    /// An address to receive change
    pub change_script_pubkey: ScriptBuf,
    /// Id used to order fund outputs
    pub change_serial_id: u64,
    /// An address to receive the outcome amount
    pub payout_script_pubkey: ScriptBuf,
    /// Id used to order CET outputs
    pub payout_serial_id: u64,
    /// A list of inputs to fund the contract
    pub inputs: Vec<TxInputInfo>,
    /// A list of dlc inputs to be used
    pub dlc_inputs: Vec<dlc_input::DlcInputInfo>,
    /// The sum of the inputs values.
    pub input_amount: Amount,
    /// The collateral put in the contract by the party
    pub collateral: Amount,
}

impl PartyParams {
    /// Returns the change output for a single party as well as the fees that
    /// they are required to pay for the fund transaction and the cet or refund transaction.
    /// The change output value already accounts for the required fees.
    /// If input amount (sum of all input values) is lower than the sum of the collateral
    /// plus the required fees, [`Error::InsufficientFunds`] is returned.
    ///
    /// The CET fee is priced as under [`FeeRule::OwnPayoutOnly`]; see
    /// [`PartyParams::funding_requirements`] for the other rule.
    pub fn get_change_output_and_fees(
        &self,
        total_collateral: Amount,
        fee_rate_per_vb: u64,
        extra_fee: Amount,
    ) -> Result<(TxOut, Amount, Amount), Error> {
        let requirements = self.funding_requirements(
            total_collateral,
            fee_rate_per_vb,
            extra_fee,
            self.payout_script_pubkey.len(),
            0,
            FeeRule::OwnPayoutOnly,
        )?;
        Ok((
            self.change_output(&requirements)?,
            requirements.fund_fee,
            requirements.cet_fee,
        ))
    }

    /// What this party's inputs must hold to fund its side of a contract with
    /// `total_collateral`, and the fees that side pays.
    ///
    /// This is the fee formula the transaction constructors use, so a coin
    /// selector can be exact without building a transaction. The result
    /// depends on the inputs' weights and the script lengths, never on
    /// [`PartyParams::input_amount`]. A party with no collateral pays nothing,
    /// and the constructors give it a zero-value change output whatever its
    /// inputs hold.
    ///
    /// A splicing party is priced on [`PartyParams::spliced`], as the spliced
    /// constructors fund it.
    ///
    /// The CET fee is priced from script lengths: `payout_script_len` is the
    /// longest script a CET pays this party, and
    /// `counterparty_payout_script_len` the longest a CET pays the
    /// counterparty. Either is the party's payout script, or a longer one a
    /// CET may pay in its place; see [`create_dlc_transactions_with_fee_rule`].
    ///
    /// `CET_BASE_WEIGHT` covers everything in a CET except the payout script
    /// bytes. In a dual funded contract each party pays half the base weight
    /// plus its own payout script, which sums to the full CET. In a single
    /// funded contract the zero-collateral party pays nothing, so under
    /// [`FeeRule::CounterpartyPayout`] the funding party also pays for the
    /// counterparty's script, otherwise the pre-signed CETs carry a lower fee
    /// rate than the one negotiated. [`FeeRule::OwnPayoutOnly`] ignores
    /// `counterparty_payout_script_len`.
    ///
    /// `extra_fee` is added to the requirement of a party with collateral;
    /// pass [`Amount::ZERO`] for none.
    pub fn funding_requirements(
        &self,
        total_collateral: Amount,
        fee_rate_per_vb: u64,
        extra_fee: Amount,
        payout_script_len: usize,
        counterparty_payout_script_len: usize,
        fee_rule: FeeRule,
    ) -> Result<FundingRequirements, Error> {
        if self.collateral == Amount::ZERO {
            return Ok(FundingRequirements::default());
        }

        let mut inputs_weight = dlc_input::get_dlc_inputs_weight(&self.dlc_inputs);

        for w in &self.inputs {
            let script_weight = util::redeem_script_to_script_sig(&w.redeem_script)?
                .len()
                .checked_mul(4)
                .ok_or(Error::InvalidArgument(format!(
                    "Redeem script checked multiplication failed. {} * 4",
                    w.redeem_script.len()
                )))?;
            inputs_weight = checked_add!(
                inputs_weight,
                TX_INPUT_BASE_WEIGHT,
                script_weight,
                w.max_witness_len
            )?;
        }

        // Value size + script length var_int + ouput script pubkey size
        let change_size = self.change_script_pubkey.len();
        // Change size is scaled by 4 from vBytes to weight units
        let change_weight = change_size
            .checked_mul(4)
            .ok_or(Error::InvalidArgument(format!(
                "Change size checked multiplication failed: {} * 4",
                change_size
            )))?;

        // If the party is funding the whole contract, then the base weight is the full base weight
        // otherwise, the base weight (nLocktime, nVersion, ...) is distributed among parties
        // independently of inputs contributed
        let this_party_fund_base_weight = if self.collateral == total_collateral {
            FUND_TX_BASE_WEIGHT
        } else {
            FUND_TX_BASE_WEIGHT / 2
        };

        let total_fund_weight = checked_add!(
            this_party_fund_base_weight,
            inputs_weight,
            change_weight,
            36
        )?;
        let fund_fee = util::weight_to_fee(total_fund_weight, fee_rate_per_vb)?;

        // If the party is funding the whole contract, then the base weight is the full base weight
        // otherwise, the base weight (nLocktime, nVersion, funding input ...) is distributed
        // among parties independently of output types
        let this_party_cet_base_weight = if self.collateral == total_collateral {
            CET_BASE_WEIGHT
        } else {
            CET_BASE_WEIGHT / 2
        };

        // size of the payout script pubkey scaled by 4 from vBytes to weight units
        let output_spk_weight = payout_script_len
            .checked_mul(4)
            .ok_or(Error::InvalidArgument(format!(
                "Output spk checked multiplication failed: {} * 4",
                payout_script_len
            )))?;
        // A party funding the whole contract also pays for the counterparty's
        // payout output, which nobody else prices.
        let counterparty_spk_weight = match fee_rule {
            FeeRule::CounterpartyPayout if self.collateral == total_collateral => {
                counterparty_payout_script_len
                    .checked_mul(4)
                    .ok_or(Error::InvalidArgument(format!(
                        "Counterparty output spk checked multiplication failed: {} * 4",
                        counterparty_payout_script_len
                    )))?
            }
            _ => 0,
        };
        let total_cet_weight = checked_add!(
            this_party_cet_base_weight,
            output_spk_weight,
            counterparty_spk_weight
        )?;
        let cet_fee = util::weight_to_fee(total_cet_weight, fee_rate_per_vb)?;

        Ok(FundingRequirements {
            required: checked_add!(self.collateral, fund_fee, cet_fee, extra_fee)?,
            fund_fee,
            cet_fee,
        })
    }

    /// These params with their inputs laid out as
    /// [`create_spliced_dlc_transactions`] funds them, which is also how a
    /// splicing party's [`PartyParams::funding_requirements`] must be priced.
    ///
    /// A splice input is listed both in `inputs` and in `dlc_inputs`. Each DLC
    /// input replaces the ordinary input with its outpoint and is listed after
    /// the remaining ordinary inputs, whatever their witness size.
    pub fn spliced(&self) -> PartyParams {
        self.with_dlc_inputs_listed(|input, dlc_inputs| {
            dlc_inputs
                .iter()
                .all(|dlc_input| dlc_input.outpoint != input.outpoint)
        })
    }

    /// These params with their inputs laid out as spliced contracts built by
    /// ddk-dlc 2.0.0-rc.8 and earlier were funded. Use it only to rebuild such
    /// a contract; new contracts use [`PartyParams::spliced`].
    ///
    /// The duplicate of a splice input was removed by dropping every ordinary
    /// input whose witness is larger than a P2WPKH witness, so an ordinary
    /// input with a larger witness was dropped too. For any other inputs the
    /// two layouts are identical.
    pub fn legacy_spliced(&self) -> PartyParams {
        self.with_dlc_inputs_listed(|input, _| input.max_witness_len <= P2WPKH_WITNESS_SIZE)
    }

    /// These params with the ordinary inputs `keep` accepts, followed by the
    /// DLC inputs listed as ordinary inputs.
    fn with_dlc_inputs_listed(
        &self,
        keep: impl Fn(&TxInputInfo, &[TxInputInfo]) -> bool,
    ) -> PartyParams {
        let dlc_inputs = self
            .dlc_inputs
            .iter()
            .map(TxInputInfo::from)
            .collect::<Vec<_>>();
        let mut inputs = self
            .inputs
            .iter()
            .filter(|input| keep(input, &dlc_inputs))
            .cloned()
            .collect::<Vec<_>>();
        inputs.extend(dlc_inputs);
        PartyParams {
            inputs,
            dlc_inputs: Vec::new(),
            ..self.clone()
        }
    }

    /// The change output this party's inputs leave once `requirements` are
    /// paid. A party without collateral funds nothing and gets a zero-value
    /// change output, which the funding transaction discards as dust.
    fn change_output(&self, requirements: &FundingRequirements) -> Result<TxOut, Error> {
        let value = if self.collateral == Amount::ZERO {
            Amount::ZERO
        } else {
            requirements.change(self.input_amount)?
        };
        Ok(TxOut {
            value,
            script_pubkey: self.change_script_pubkey.clone(),
        })
    }

    fn get_unsigned_tx_inputs_and_serial_ids(
        &self,
        sequence: Sequence,
    ) -> Result<(Vec<TxIn>, Vec<u64>), Error> {
        let mut tx_ins = Vec::with_capacity(self.inputs.len());
        let mut serial_ids = Vec::with_capacity(self.inputs.len());

        for input in &self.inputs {
            let tx_in = TxIn {
                previous_output: input.outpoint,
                script_sig: util::redeem_script_to_script_sig(&input.redeem_script)?,
                sequence,
                witness: Witness::new(),
            };
            tx_ins.push(tx_in);
            serial_ids.push(input.serial_id);
        }

        Ok((tx_ins, serial_ids))
    }
}

/// Create the transactions for a DLC contract based on the provided parameters
/// This function is used to create the transactions for a DLC contract when the
/// offer and accept parameters are spliced together.
#[allow(clippy::too_many_arguments)]
pub fn create_spliced_dlc_transactions(
    offer_params: &PartyParams,
    accept_params: &PartyParams,
    payouts: &[Payout],
    refund_lock_time: u32,
    fee_rate_per_vb: u64,
    fund_lock_time: u32,
    cet_lock_time: u32,
    fund_output_serial_id: u64,
    contract_flags: u8,
) -> Result<DlcTransactions, Error> {
    create_spliced_dlc_transactions_with_fee_rule(
        offer_params,
        accept_params,
        payouts,
        refund_lock_time,
        fee_rate_per_vb,
        fund_lock_time,
        cet_lock_time,
        fund_output_serial_id,
        contract_flags,
        FeeRule::default(),
        accept_params.payout_script_pubkey.len(),
    )
}

/// [`create_spliced_dlc_transactions`] under an explicit [`FeeRule`], with the
/// CET fee reserved for an accepting party's output of `accept_cet_script_len`
/// script bytes; see [`create_dlc_transactions_with_fee_rule`].
#[allow(clippy::too_many_arguments)]
pub fn create_spliced_dlc_transactions_with_fee_rule(
    offer_params: &PartyParams,
    accept_params: &PartyParams,
    payouts: &[Payout],
    refund_lock_time: u32,
    fee_rate_per_vb: u64,
    fund_lock_time: u32,
    cet_lock_time: u32,
    fund_output_serial_id: u64,
    contract_flags: u8,
    fee_rule: FeeRule,
    accept_cet_script_len: usize,
) -> Result<DlcTransactions, Error> {
    create_dlc_transactions_with_fee_rule(
        &offer_params.spliced(),
        &accept_params.spliced(),
        payouts,
        refund_lock_time,
        fee_rate_per_vb,
        fund_lock_time,
        cet_lock_time,
        fund_output_serial_id,
        contract_flags,
        fee_rule,
        accept_cet_script_len,
    )
}

/// Create the transactions for a DLC contract based on the provided parameters
#[allow(clippy::too_many_arguments)]
pub fn create_dlc_transactions(
    offer_params: &PartyParams,
    accept_params: &PartyParams,
    payouts: &[Payout],
    refund_lock_time: u32,
    fee_rate_per_vb: u64,
    fund_lock_time: u32,
    cet_lock_time: u32,
    fund_output_serial_id: u64,
    contract_flags: u8,
) -> Result<DlcTransactions, Error> {
    create_dlc_transactions_with_fee_rule(
        offer_params,
        accept_params,
        payouts,
        refund_lock_time,
        fee_rate_per_vb,
        fund_lock_time,
        cet_lock_time,
        fund_output_serial_id,
        contract_flags,
        FeeRule::default(),
        accept_params.payout_script_pubkey.len(),
    )
}

/// [`create_dlc_transactions`] under an explicit [`FeeRule`], with the CET
/// fee reserved for an accepting party's output of `accept_cet_script_len`
/// script bytes.
///
/// That is the length of the longest script a CET pays the accepting party:
/// its payout script, or a longer one a CET may pay in its place. The CETs
/// built here pay its payout script; a caller that puts a longer script in
/// some of them passes that script's length, so those CETs keep the fee rate.
#[allow(clippy::too_many_arguments)]
pub fn create_dlc_transactions_with_fee_rule(
    offer_params: &PartyParams,
    accept_params: &PartyParams,
    payouts: &[Payout],
    refund_lock_time: u32,
    fee_rate_per_vb: u64,
    fund_lock_time: u32,
    cet_lock_time: u32,
    fund_output_serial_id: u64,
    contract_flags: u8,
    fee_rule: FeeRule,
    accept_cet_script_len: usize,
) -> Result<DlcTransactions, Error> {
    let (fund_tx, funding_witness_script) = create_fund_transaction_with_fees_and_rule(
        offer_params,
        accept_params,
        fee_rate_per_vb,
        fund_lock_time,
        fund_output_serial_id,
        Amount::ZERO,
        fee_rule,
        accept_cet_script_len,
    )?;
    let fund_outpoint = OutPoint {
        txid: fund_tx.compute_txid(),
        vout: util::get_output_for_script_pubkey(&fund_tx, &funding_witness_script.to_p2wsh())
            .expect("to find the funding script pubkey")
            .0 as u32,
    };
    let (cets, refund_tx) = create_cets_and_refund_tx(
        offer_params,
        accept_params,
        fund_outpoint,
        payouts,
        refund_lock_time,
        cet_lock_time,
        None,
        contract_flags,
    )?;

    Ok(DlcTransactions {
        fund: fund_tx,
        cets,
        refund: refund_tx,
        funding_witness_script,
        pending_close_txs: vec![],
    })
}

/// Create a funding transaction with fees.
pub fn create_fund_transaction_with_fees(
    offer_params: &PartyParams,
    accept_params: &PartyParams,
    fee_rate_per_vb: u64,
    fund_lock_time: u32,
    fund_output_serial_id: u64,
    extra_fee: Amount,
) -> Result<(Transaction, ScriptBuf), Error> {
    create_fund_transaction_with_fees_and_rule(
        offer_params,
        accept_params,
        fee_rate_per_vb,
        fund_lock_time,
        fund_output_serial_id,
        extra_fee,
        FeeRule::default(),
        accept_params.payout_script_pubkey.len(),
    )
}

/// [`create_fund_transaction_with_fees`] under an explicit [`FeeRule`], with
/// the CET fee reserved for an accepting party's output of
/// `accept_cet_script_len` script bytes; see
/// [`create_dlc_transactions_with_fee_rule`].
#[allow(clippy::too_many_arguments)]
pub fn create_fund_transaction_with_fees_and_rule(
    offer_params: &PartyParams,
    accept_params: &PartyParams,
    fee_rate_per_vb: u64,
    fund_lock_time: u32,
    fund_output_serial_id: u64,
    extra_fee: Amount,
    fee_rule: FeeRule,
    accept_cet_script_len: usize,
) -> Result<(Transaction, ScriptBuf), Error> {
    let total_collateral = checked_add!(offer_params.collateral, accept_params.collateral)?;

    let offer_requirements = offer_params.funding_requirements(
        total_collateral,
        fee_rate_per_vb,
        extra_fee,
        offer_params.payout_script_pubkey.len(),
        accept_cet_script_len,
        fee_rule,
    )?;
    let offer_change_output = offer_params.change_output(&offer_requirements)?;
    let accept_requirements = accept_params.funding_requirements(
        total_collateral,
        fee_rate_per_vb,
        extra_fee,
        accept_cet_script_len,
        offer_params.payout_script_pubkey.len(),
        fee_rule,
    )?;
    let accept_change_output = accept_params.change_output(&accept_requirements)?;

    let fund_output_value = checked_add!(offer_params.input_amount, accept_params.input_amount)?
        - offer_change_output.value
        - accept_change_output.value
        - offer_requirements.fund_fee
        - accept_requirements.fund_fee
        - extra_fee;

    assert_eq!(
        total_collateral + offer_requirements.cet_fee + accept_requirements.cet_fee + extra_fee,
        fund_output_value
    );

    assert_eq!(
        offer_params.input_amount + accept_params.input_amount,
        fund_output_value
            + offer_change_output.value
            + accept_change_output.value
            + offer_requirements.fund_fee
            + accept_requirements.fund_fee
            + extra_fee
    );

    let fund_sequence = util::get_sequence(fund_lock_time);
    let (offer_tx_ins, offer_inputs_serial_ids) =
        offer_params.get_unsigned_tx_inputs_and_serial_ids(fund_sequence)?;
    let (accept_tx_ins, accept_inputs_serial_ids) =
        accept_params.get_unsigned_tx_inputs_and_serial_ids(fund_sequence)?;

    let funding_witness_script =
        make_funding_redeemscript(&offer_params.fund_pubkey, &accept_params.fund_pubkey);

    let fund_tx = create_funding_transaction(
        &funding_witness_script,
        fund_output_value,
        &offer_tx_ins,
        &offer_inputs_serial_ids,
        &accept_tx_ins,
        &accept_inputs_serial_ids,
        offer_change_output,
        offer_params.change_serial_id,
        accept_change_output,
        accept_params.change_serial_id,
        fund_output_serial_id,
        fund_lock_time,
    );

    Ok((fund_tx, funding_witness_script))
}

/// Create the contract execution transactions and refund transaction.
#[allow(clippy::too_many_arguments)]
pub fn create_cets_and_refund_tx(
    offer_params: &PartyParams,
    accept_params: &PartyParams,
    prev_outpoint: OutPoint,
    payouts: &[Payout],
    refund_lock_time: u32,
    cet_lock_time: u32,
    cet_nsequence: Option<Sequence>,
    contract_flags: u8,
) -> Result<(Vec<Transaction>, Transaction), Error> {
    let total_collateral = checked_add!(offer_params.collateral, accept_params.collateral)?;

    let has_proper_outcomes = payouts.iter().all(|o| {
        let total = checked_add!(o.offer, o.accept);
        if let Ok(total) = total {
            total == total_collateral
        } else {
            false
        }
    });

    if !has_proper_outcomes {
        return Err(Error::InvalidArgument(
            "Payouts do not sum to total collateral".to_string(),
        ));
    }

    let cet_input = TxIn {
        previous_output: prev_outpoint,
        witness: Witness::default(),
        script_sig: ScriptBuf::default(),
        sequence: cet_nsequence.unwrap_or_else(|| util::get_sequence(cet_lock_time)),
    };

    let cets = create_cets(
        &cet_input,
        &offer_params.payout_script_pubkey,
        offer_params.payout_serial_id,
        &accept_params.payout_script_pubkey,
        accept_params.payout_serial_id,
        payouts,
        cet_lock_time,
    );

    let (offer_refund_value, accept_refund_value) = if contract_flags & REFUND_TO_ACCEPTER_FLAG != 0
    {
        (Amount::ZERO, total_collateral)
    } else {
        (offer_params.collateral, accept_params.collateral)
    };

    let offer_refund_output = TxOut {
        value: offer_refund_value,
        script_pubkey: offer_params.payout_script_pubkey.clone(),
    };

    let accept_refund_ouput = TxOut {
        value: accept_refund_value,
        script_pubkey: accept_params.payout_script_pubkey.clone(),
    };

    let refund_input = TxIn {
        previous_output: prev_outpoint,
        witness: Witness::default(),
        script_sig: ScriptBuf::default(),
        sequence: util::ENABLE_LOCKTIME,
    };

    let refund_tx = create_refund_transaction(
        offer_refund_output,
        accept_refund_ouput,
        refund_input,
        refund_lock_time,
    );

    Ok((cets, refund_tx))
}

/// Create a contract execution transaction
pub fn create_cet(
    offer_output: TxOut,
    offer_payout_serial_id: u64,
    accept_output: TxOut,
    accept_payout_serial_id: u64,
    fund_tx_in: &TxIn,
    lock_time: u32,
) -> Transaction {
    let mut output: Vec<TxOut> = if offer_payout_serial_id < accept_payout_serial_id {
        vec![offer_output, accept_output]
    } else {
        vec![accept_output, offer_output]
    };

    output = util::discard_dust(output, DUST_LIMIT);

    Transaction {
        version: TX_VERSION,
        lock_time: LockTime::from_consensus(lock_time),
        input: vec![fund_tx_in.clone()],
        output,
    }
}

/// Create a set of contract execution transaction for each provided outcome
pub fn create_cets(
    fund_tx_input: &TxIn,
    offer_payout_script_pubkey: &Script,
    offer_payout_serial_id: u64,
    accept_payout_script_pubkey: &Script,
    accept_payout_serial_id: u64,
    payouts: &[Payout],
    lock_time: u32,
) -> Vec<Transaction> {
    let mut txs: Vec<Transaction> = Vec::with_capacity(payouts.len());
    for payout in payouts {
        let offer_output = TxOut {
            value: payout.offer,
            script_pubkey: offer_payout_script_pubkey.to_owned(),
        };
        let accept_output = TxOut {
            value: payout.accept,
            script_pubkey: accept_payout_script_pubkey.to_owned(),
        };
        let tx = create_cet(
            offer_output,
            offer_payout_serial_id,
            accept_output,
            accept_payout_serial_id,
            fund_tx_input,
            lock_time,
        );

        txs.push(tx);
    }

    txs
}

/// Create a funding transaction
#[allow(clippy::too_many_arguments)]
pub fn create_funding_transaction(
    funding_witness_script: &Script,
    output_amount: Amount,
    offer_inputs: &[TxIn],
    offer_inputs_serial_ids: &[u64],
    accept_inputs: &[TxIn],
    accept_inputs_serial_ids: &[u64],
    offer_change_output: TxOut,
    offer_change_serial_id: u64,
    accept_change_output: TxOut,
    accept_change_serial_id: u64,
    fund_output_serial_id: u64,
    lock_time: u32,
) -> Transaction {
    let fund_tx_out = TxOut {
        value: output_amount,
        script_pubkey: funding_witness_script.to_p2wsh(),
    };

    let output: Vec<TxOut> = {
        let serial_ids = vec![
            fund_output_serial_id,
            offer_change_serial_id,
            accept_change_serial_id,
        ];
        util::discard_dust(
            util::order_by_serial_ids(
                vec![fund_tx_out, offer_change_output, accept_change_output],
                &serial_ids,
            ),
            DUST_LIMIT,
        )
    };

    let input = util::order_by_serial_ids(
        [offer_inputs, accept_inputs].concat(),
        &[offer_inputs_serial_ids, accept_inputs_serial_ids].concat(),
    );

    Transaction {
        version: TX_VERSION,
        lock_time: LockTime::from_consensus(lock_time),
        input,
        output,
    }
}

/// Create a refund transaction
pub fn create_refund_transaction(
    offer_output: TxOut,
    accept_output: TxOut,
    funding_input: TxIn,
    locktime: u32,
) -> Transaction {
    let output = util::discard_dust(vec![offer_output, accept_output], DUST_LIMIT);
    Transaction {
        version: TX_VERSION,
        lock_time: LockTime::from_consensus(locktime),
        input: vec![funding_input],
        output,
    }
}

/// Create a transaction for collaboratively closing a contract.
///
/// The transaction pays a fee at `fee_rate_per_vb` out of the fund output: the
/// surplus of the fund output over the two payouts (the CET fee reserve) is
/// returned to the parties evenly once the close fee is taken, each party
/// covering half. Truncated satoshis and any share a party cannot cover are
/// left to the fee.
///
/// The offeror can provide additional inputs to pay the close fee and prevent
/// the free option problem.
#[allow(clippy::too_many_arguments)]
pub fn create_collaborative_close_transaction(
    offer_params: &PartyParams,
    offer_payout: Amount,
    accept_params: &PartyParams,
    accept_payout: Amount,
    fund_outpoint: OutPoint,
    fund_output_amount: Amount,
    fee_rate_per_vb: u64,
    additional_inputs: &[OutPoint],
) -> Result<Transaction, Error> {
    let mut inputs = vec![TxIn {
        previous_output: fund_outpoint,
        witness: Witness::default(),
        script_sig: ScriptBuf::default(),
        sequence: util::DISABLE_LOCKTIME,
    }];
    inputs.extend(additional_inputs.iter().map(|input| TxIn {
        previous_output: *input,
        witness: Witness::default(),
        script_sig: ScriptBuf::default(),
        sequence: util::DISABLE_LOCKTIME,
    }));

    // The close transaction has the structure of a CET (fund input plus the
    // two payout outputs); additional fee-paying inputs are counted with a
    // P2WPKH witness.
    let output_spk_weight = (offer_params.payout_script_pubkey.len()
        + accept_params.payout_script_pubkey.len())
    .checked_mul(4)
    .ok_or_else(|| Error::InvalidArgument("Output spk weight overflow".to_string()))?;
    let additional_input_weight = additional_inputs
        .len()
        .checked_mul(TX_INPUT_BASE_WEIGHT + P2WPKH_WITNESS_SIZE)
        .ok_or_else(|| Error::InvalidArgument("Additional input weight overflow".to_string()))?;
    let total_weight = CET_BASE_WEIGHT + output_spk_weight + additional_input_weight;
    let fee = util::weight_to_fee(total_weight, fee_rate_per_vb)?;

    let total_payout = offer_payout
        .checked_add(accept_payout)
        .ok_or_else(|| Error::InvalidArgument("Payout overflow".to_string()))?;
    if fund_output_amount < total_payout {
        return Err(Error::InvalidArgument(
            "Payouts are greater than the fund output value".to_string(),
        ));
    }
    if fund_output_amount <= fee {
        return Err(Error::InvalidArgument(
            "Fund output value cannot cover the close transaction fee".to_string(),
        ));
    }
    let surplus = fund_output_amount - total_payout;

    let half_net = (surplus.to_sat() as i64 - fee.to_sat() as i64) / 2;
    let offer_value = (offer_payout.to_sat() as i64 + half_net).max(0) as u64;
    let accept_value = (accept_payout.to_sat() as i64 + half_net).max(0) as u64;

    let offer_output = TxOut {
        value: Amount::from_sat(offer_value),
        script_pubkey: offer_params.payout_script_pubkey.clone(),
    };

    let accept_output = TxOut {
        value: Amount::from_sat(accept_value),
        script_pubkey: accept_params.payout_script_pubkey.clone(),
    };

    let mut output: Vec<TxOut> = if offer_params.payout_serial_id < accept_params.payout_serial_id {
        vec![offer_output, accept_output]
    } else {
        vec![accept_output, offer_output]
    };

    output = util::discard_dust(output, DUST_LIMIT);

    Ok(Transaction {
        version: TX_VERSION,
        lock_time: LockTime::ZERO,
        input: inputs,
        output,
    })
}

/// Create the multisig redeem script for the funding output
pub fn make_funding_redeemscript(a: &PublicKey, b: &PublicKey) -> ScriptBuf {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };

    Builder::new()
        .push_opcode(opcodes::all::OP_PUSHNUM_2)
        .push_slice(first.serialize())
        .push_slice(second.serialize())
        .push_opcode(opcodes::all::OP_PUSHNUM_2)
        .push_opcode(opcodes::all::OP_CHECKMULTISIG)
        .into_script()
}

fn get_oracle_sig_point<C: secp256k1_zkp::Verification>(
    secp: &Secp256k1<C>,
    oracle_info: &OracleInfo,
    msgs: &[Message],
) -> Result<PublicKey, Error> {
    if oracle_info.nonces.len() < msgs.len() {
        return Err(Error::InvalidArgument(format!(
            "Oracle info nonces length is less than msgs length: {} < {}",
            oracle_info.nonces.len(),
            msgs.len()
        )));
    }

    let sig_points: Vec<PublicKey> = oracle_info
        .nonces
        .iter()
        .zip(msgs.iter())
        .map(|(nonce, msg)| {
            secp_utils::schnorrsig_compute_sig_point(secp, &oracle_info.public_key, nonce, msg)
        })
        .collect::<Result<Vec<PublicKey>, Error>>()?;
    Ok(PublicKey::combine_keys(
        &sig_points.iter().collect::<Vec<_>>(),
    )?)
}

/// Get an adaptor point generated using the given oracle information and messages.
pub fn get_adaptor_point_from_oracle_info<C: Verification>(
    secp: &Secp256k1<C>,
    oracle_infos: &[OracleInfo],
    msgs: &[Vec<Message>],
) -> Result<PublicKey, Error> {
    if oracle_infos.is_empty() || msgs.is_empty() {
        return Err(Error::InvalidArgument(format!(
            "Oracle infos or msgs is empty. oracle_infos={} msgs={}",
            oracle_infos.len(),
            msgs.len()
        )));
    }

    let mut oracle_sigpoints = Vec::with_capacity(msgs[0].len());
    for (i, info) in oracle_infos.iter().enumerate() {
        oracle_sigpoints.push(get_oracle_sig_point(secp, info, &msgs[i])?);
    }
    Ok(PublicKey::combine_keys(
        &oracle_sigpoints.iter().collect::<Vec<_>>(),
    )?)
}

/// Create an adaptor signature for the given cet using the provided adaptor point.
pub fn create_cet_adaptor_sig_from_point<C: secp256k1_zkp::Signing>(
    secp: &secp256k1_zkp::Secp256k1<C>,
    cet: &Transaction,
    adaptor_point: &PublicKey,
    funding_sk: &SecretKey,
    funding_witness_script: &Script,
    fund_output_value: Amount,
) -> Result<EcdsaAdaptorSignature, Error> {
    let sig_hash = util::get_sig_hash_msg(cet, 0, funding_witness_script, fund_output_value)?;

    #[cfg(feature = "std")]
    let res = EcdsaAdaptorSignature::encrypt(secp, &sig_hash, funding_sk, adaptor_point);

    #[cfg(not(feature = "std"))]
    let res =
        EcdsaAdaptorSignature::encrypt_no_aux_rand(secp, &sig_hash, funding_sk, adaptor_point);

    Ok(res)
}

/// Create an adaptor signature for the given cet using the provided oracle infos.
pub fn create_cet_adaptor_sig_from_oracle_info(
    secp: &secp256k1_zkp::Secp256k1<secp256k1_zkp::All>,
    cet: &Transaction,
    oracle_infos: &[OracleInfo],
    funding_sk: &SecretKey,
    funding_witness_script: &Script,
    fund_output_value: Amount,
    msgs: &[Vec<Message>],
) -> Result<EcdsaAdaptorSignature, Error> {
    let adaptor_point = get_adaptor_point_from_oracle_info(secp, oracle_infos, msgs)?;
    create_cet_adaptor_sig_from_point(
        secp,
        cet,
        &adaptor_point,
        funding_sk,
        funding_witness_script,
        fund_output_value,
    )
}

/// Crerate a set of adaptor signatures for the given cet/message pairs.
pub fn create_cet_adaptor_sigs_from_points<C: secp256k1_zkp::Signing>(
    secp: &secp256k1_zkp::Secp256k1<C>,
    inputs: &[(&Transaction, &PublicKey)],
    funding_sk: &SecretKey,
    funding_witness_script: &Script,
    fund_output_value: Amount,
) -> Result<Vec<EcdsaAdaptorSignature>, Error> {
    inputs
        .iter()
        .map(|(cet, adaptor_point)| {
            create_cet_adaptor_sig_from_point(
                secp,
                cet,
                adaptor_point,
                funding_sk,
                funding_witness_script,
                fund_output_value,
            )
        })
        .collect()
}

/// Crerate a set of adaptor signatures for the given cet/message pairs.
pub fn create_cet_adaptor_sigs_from_oracle_info(
    secp: &secp256k1_zkp::Secp256k1<secp256k1_zkp::All>,
    cets: &[Transaction],
    oracle_infos: &[OracleInfo],
    funding_sk: &SecretKey,
    funding_witness_script: &Script,
    fund_output_value: Amount,
    msgs: &[Vec<Vec<Message>>],
) -> Result<Vec<EcdsaAdaptorSignature>, Error> {
    if msgs.len() != cets.len() {
        return Err(Error::InvalidArgument(format!(
            "Msgs length is not equal to cets length. msgs={} cets={}",
            msgs.len(),
            cets.len()
        )));
    }

    cets.iter()
        .zip(msgs.iter())
        .map(|(cet, msg)| {
            create_cet_adaptor_sig_from_oracle_info(
                secp,
                cet,
                oracle_infos,
                funding_sk,
                funding_witness_script,
                fund_output_value,
                msg,
            )
        })
        .collect()
}

/// Sums the `s` values of the given oracle signatures into the secret that
/// decrypts a CET adaptor signature.
///
/// Every `s` value must be a valid non-zero scalar and so must the running
/// sum. A malformed signature is reported as an error, never unwrapped, since
/// attestations can come from outside the process.
fn signatures_to_secret(signatures: &[Vec<SchnorrSignature>]) -> Result<SecretKey, Error> {
    let s_values = signatures
        .iter()
        .flatten()
        .map(|x| secp_utils::schnorrsig_decompose(x).map(|(_, s)| s))
        .collect::<Result<Vec<&[u8]>, Error>>()?;
    let (first, rest) = s_values.split_first().ok_or_else(|| {
        Error::InvalidArgument("No oracle signatures to build the adaptor secret from".to_string())
    })?;
    let secret = SecretKey::from_slice(first)?;

    rest.iter()
        .try_fold(secret, |accum, s| -> Result<SecretKey, Error> {
            let sec = SecretKey::from_slice(s)?;
            Ok(accum.add_tweak(&Scalar::from(sec))?)
        })
}

/// Sign the given cet using own private key, adapt the counter party signature
/// and place both signatures and the funding multi sig script pubkey on the
/// witness stack
#[allow(clippy::too_many_arguments)]
pub fn sign_cet<C: secp256k1_zkp::Signing>(
    secp: &secp256k1_zkp::Secp256k1<C>,
    cet: &mut Transaction,
    adaptor_signature: &EcdsaAdaptorSignature,
    oracle_signatures: &[Vec<SchnorrSignature>],
    funding_sk: &SecretKey,
    other_pk: &PublicKey,
    funding_witness_script: &Script,
    fund_output_value: Amount,
) -> Result<(), Error> {
    let adaptor_secret = signatures_to_secret(oracle_signatures)?;
    let adapted_sig = adaptor_signature.decrypt(&adaptor_secret)?;

    util::sign_multi_sig_input(
        secp,
        cet,
        &adapted_sig,
        other_pk,
        funding_sk,
        funding_witness_script,
        fund_output_value,
        0,
    )?;

    Ok(())
}

/// Verify that a given adaptor signature for a given cet is valid with respect
/// to an adaptor point.
pub fn verify_cet_adaptor_sig_from_point(
    secp: &Secp256k1<secp256k1_zkp::All>,
    adaptor_sig: &EcdsaAdaptorSignature,
    cet: &Transaction,
    adaptor_point: &PublicKey,
    pubkey: &PublicKey,
    funding_witness_script: &Script,
    total_collateral: Amount,
) -> Result<(), Error> {
    let sig_hash = util::get_sig_hash_msg(cet, 0, funding_witness_script, total_collateral)?;
    adaptor_sig.verify(secp, &sig_hash, pubkey, adaptor_point)?;
    Ok(())
}

/// Verify that a given adaptor signature for a given cet is valid with respect
/// to an oracle public key, nonce and a given message.
#[allow(clippy::too_many_arguments)]
pub fn verify_cet_adaptor_sig_from_oracle_info(
    secp: &Secp256k1<secp256k1_zkp::All>,
    adaptor_sig: &EcdsaAdaptorSignature,
    cet: &Transaction,
    oracle_infos: &[OracleInfo],
    pubkey: &PublicKey,
    funding_witness_script: &Script,
    total_collateral: Amount,
    msgs: &[Vec<Message>],
) -> Result<(), Error> {
    let adaptor_point = get_adaptor_point_from_oracle_info(secp, oracle_infos, msgs)?;
    verify_cet_adaptor_sig_from_point(
        secp,
        adaptor_sig,
        cet,
        &adaptor_point,
        pubkey,
        funding_witness_script,
        total_collateral,
    )
}

/// Verify a signature for a given transaction input.
pub fn verify_tx_input_sig<V: Verification>(
    secp: &Secp256k1<V>,
    signature: &Signature,
    tx: &Transaction,
    input_index: usize,
    script_pubkey: &Script,
    value: Amount,
    pk: &PublicKey,
) -> Result<(), Error> {
    let sig_hash_msg = util::get_sig_hash_msg(tx, input_index, script_pubkey, value)?;
    secp.verify_ecdsa(&sig_hash_msg, signature, pk)?;
    Ok(())
}

/// Verifies that `witness` spends the ordinary (non-DLC) funding input `input`
/// at `input_index` of the funding transaction `fund_tx`.
///
/// `prevouts` are the outputs spent by every input of `fund_tx`, in input
/// order: a Taproot signature commits to all of them.
///
/// Three kinds of coin can be verified: native P2WPKH, P2SH-wrapped P2WPKH
/// (whose program is `input.redeem_script`), and a Taproot key-path spend.
/// For those, the witness must belong to the key that owns the coin and sign
/// the whole transaction: `SIGHASH_ALL`, or Taproot's default, which commits
/// to the same data. A signature that commits to less would let the signer's
/// coin be moved into a different transaction. The input's script signature
/// must be empty for a native coin and the single push of the redeem script
/// for a wrapped one, or the spend is invalid however good the signature is.
///
/// Any other script type (P2WSH, P2SH-P2WSH, a Taproot script-path spend, ...)
/// returns [`Error::UnsupportedScriptType`]: the witness has not been checked
/// and must not be treated as valid, but it is not known to be invalid either.
///
/// Whatever the script type, a witness longer than `input.max_witness_len`
/// (its serialized size, as counted in the transaction weight) returns
/// [`Error::WitnessTooLong`]: the funding fee was computed from the declared
/// bound, so a longer witness pays less than the agreed fee rate.
pub fn verify_funding_witness<C: Verification>(
    secp: &Secp256k1<C>,
    fund_tx: &Transaction,
    input_index: usize,
    input: &TxInputInfo,
    prevouts: &[TxOut],
    witness: &Witness,
) -> Result<(), Error> {
    let invalid = |message: &str| Error::InvalidArgument(format!("input {input_index}: {message}"));
    let tx_in = fund_tx
        .input
        .get(input_index)
        .ok_or_else(|| invalid("the funding transaction has no such input"))?;
    if tx_in.previous_output != input.outpoint {
        return Err(invalid("the funding input spends a different outpoint"));
    }
    if prevouts.len() != fund_tx.input.len() {
        return Err(invalid(
            "expected one previous output per funding transaction input",
        ));
    }
    if witness.size() > input.max_witness_len {
        return Err(Error::WitnessTooLong {
            witness_len: witness.size(),
            max_witness_len: input.max_witness_len,
        });
    }
    let prevout = &prevouts[input_index];
    let elements: Vec<&[u8]> = witness.iter().collect();

    let program = if input.redeem_script.is_empty() {
        &prevout.script_pubkey
    } else if input.redeem_script.to_p2sh() == prevout.script_pubkey {
        &input.redeem_script
    } else {
        return Err(invalid(
            "the redeem script does not hash to the previous output",
        ));
    };
    // More than one element on a Taproot output is a script-path spend (or
    // carries an annex), which is not checked here.
    let taproot_key_path =
        program.is_p2tr() && input.redeem_script.is_empty() && elements.len() <= 1;
    if !program.is_p2wpkh() && !taproot_key_path {
        return Err(Error::UnsupportedScriptType);
    }
    if tx_in.script_sig != util::redeem_script_to_script_sig(&input.redeem_script)? {
        return Err(invalid(
            "the script signature must be empty for a native SegWit coin and push the redeem \
             script for a wrapped one",
        ));
    }

    if taproot_key_path {
        let [element] = elements[..] else {
            return Err(invalid("a Taproot key-path witness is a single signature"));
        };
        let signature = bitcoin::taproot::Signature::from_slice(element)
            .map_err(|e| invalid(&format!("not a Taproot signature: {e}")))?;
        // `from_slice` reads a trailing 0x00 as the default sighash type, but
        // BIP-341 makes a 65-byte signature with hash type 0x00 invalid: the
        // default is only ever the 64-byte form.
        if signature.sighash_type == TapSighashType::Default && element.len() != 64 {
            return Err(invalid(
                "a 65-byte Taproot signature must not use hash type 0x00",
            ));
        }
        if !matches!(
            signature.sighash_type,
            TapSighashType::Default | TapSighashType::All
        ) {
            return Err(invalid(&format!(
                "signature uses {}, SIGHASH_ALL is required",
                signature.sighash_type
            )));
        }
        let output_key = XOnlyPublicKey::from_slice(&program.as_bytes()[2..])?;
        let sighash = SighashCache::new(fund_tx)
            .taproot_key_spend_signature_hash(
                input_index,
                &Prevouts::All(prevouts),
                signature.sighash_type,
            )
            .map_err(|e| invalid(&e.to_string()))?;
        secp.verify_schnorr(
            &signature.signature,
            &Message::from_digest(sighash.to_byte_array()),
            &output_key,
        )?;
        return Ok(());
    }

    let [signature, public_key] = elements[..] else {
        return Err(invalid("a P2WPKH witness is a signature and a public key"));
    };
    let signature = util::sighash_all_signature(signature)?;
    let public_key = bitcoin::PublicKey::from_slice(public_key)
        .map_err(|e| invalid(&format!("not a public key: {e}")))?;
    let key_hash = public_key
        .wpubkey_hash()
        .map_err(|e| invalid(&e.to_string()))?;
    if ScriptBuf::new_p2wpkh(&key_hash) != *program {
        return Err(invalid("the public key does not own the coin"));
    }
    let sighash = SighashCache::new(fund_tx).p2wpkh_signature_hash(
        input_index,
        program,
        prevout.value,
        EcdsaSighashType::All,
    )?;
    secp.verify_ecdsa(
        &Message::from_digest(sighash.to_byte_array()),
        &signature,
        &public_key.inner,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::blockdata::script::ScriptBuf;
    use bitcoin::blockdata::transaction::OutPoint;
    use bitcoin::consensus::encode::Encodable;
    use bitcoin::hashes::Hash;
    use bitcoin::hashes::HashEngine;
    use bitcoin::sighash::EcdsaSighashType;
    use bitcoin::{Address, CompressedPublicKey, Network, Txid};
    use secp256k1_zkp::{
        rand::{Rng, RngCore},
        Keypair, PublicKey, Secp256k1, SecretKey, Signing,
    };
    use std::fmt::Write;
    use std::str::FromStr;
    use util;

    #[test]
    fn signatures_to_secret_rejects_an_empty_signature_set() {
        assert!(matches!(
            signatures_to_secret(&[]),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            signatures_to_secret(&[Vec::new()]),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn signatures_to_secret_rejects_a_zero_s_value() {
        let secp = Secp256k1::new();
        let keypair = Keypair::from_secret_key(&secp, &SecretKey::from_slice(&[7; 32]).unwrap());
        let valid = secp.sign_schnorr_no_aux_rand(&Message::from_digest([1; 32]), &keypair);

        // A well-formed 64-byte signature whose `s` is zero cannot be a secret
        // key. It must be reported wherever it sits in the signature set.
        let mut bytes = [0u8; 64];
        bytes[..32].copy_from_slice(&keypair.x_only_public_key().0.serialize());
        let zero_s = SchnorrSignature::from_slice(&bytes).unwrap();

        assert!(signatures_to_secret(&[vec![zero_s]]).is_err());
        assert!(signatures_to_secret(&[vec![valid], vec![zero_s]]).is_err());
        assert!(signatures_to_secret(&[vec![valid, zero_s]]).is_err());
        assert!(signatures_to_secret(&[vec![valid], vec![valid]]).is_ok());
    }

    fn create_txin_vec(sequence: Sequence) -> Vec<TxIn> {
        let mut inputs = Vec::new();
        let txin = TxIn {
            previous_output: OutPoint::default(),
            script_sig: ScriptBuf::new(),
            sequence,
            witness: Witness::new(),
        };
        inputs.push(txin);
        inputs
    }

    fn create_multi_party_pub_keys() -> (PublicKey, PublicKey) {
        let secp = Secp256k1::new();
        let secret_key =
            SecretKey::from_str("0000000000000000000000000000000000000000000000000000000000000001")
                .unwrap();
        let pk = PublicKey::from_secret_key(&secp, &secret_key);
        let pk1 = pk;

        (pk, pk1)
    }

    fn create_test_tx_io() -> (TxOut, TxOut, TxIn) {
        let offer = TxOut {
            value: DUST_LIMIT + Amount::from_sat(1),
            script_pubkey: ScriptBuf::new(),
        };

        let accept = TxOut {
            value: DUST_LIMIT + Amount::from_sat(2),
            script_pubkey: ScriptBuf::new(),
        };

        let funding = TxIn {
            previous_output: OutPoint::default(),
            script_sig: ScriptBuf::new(),
            sequence: Sequence(3),
            witness: Witness::new(),
        };

        (offer, accept, funding)
    }

    #[test]
    fn create_refund_transaction_test() {
        let (offer, accept, funding) = create_test_tx_io();

        let refund_transaction = create_refund_transaction(offer, accept, funding, 0);
        assert_eq!(Version::TWO, refund_transaction.version);
        assert_eq!(0, refund_transaction.lock_time.to_consensus_u32());
        assert_eq!(
            DUST_LIMIT + Amount::from_sat(1),
            refund_transaction.output[0].value
        );
        assert_eq!(
            DUST_LIMIT + Amount::from_sat(2),
            refund_transaction.output[1].value
        );
        assert_eq!(3, refund_transaction.input[0].sequence.0);
    }

    #[test]
    fn create_funding_transaction_test() {
        let (pk, pk1) = create_multi_party_pub_keys();

        let offer_inputs = create_txin_vec(Sequence::ZERO);
        let accept_inputs = create_txin_vec(Sequence(1));

        let change = Amount::from_sat(1000);

        let total_collateral = Amount::from_sat(31415);

        let offer_change_output = TxOut {
            value: change,
            script_pubkey: ScriptBuf::new(),
        };
        let accept_change_output = TxOut {
            value: change,
            script_pubkey: ScriptBuf::new(),
        };
        let funding_witness_script = make_funding_redeemscript(&pk, &pk1);

        let transaction = create_funding_transaction(
            &funding_witness_script,
            total_collateral,
            &offer_inputs,
            &[1],
            &accept_inputs,
            &[2],
            offer_change_output,
            0,
            accept_change_output,
            1,
            0,
            0,
        );

        assert_eq!(transaction.input[0].sequence.0, 0);
        assert_eq!(transaction.input[1].sequence.0, 1);

        assert_eq!(transaction.output[0].value, total_collateral);
        assert_eq!(transaction.output[1].value, change);
        assert_eq!(transaction.output[2].value, change);
        assert_eq!(transaction.output.len(), 3);
    }

    #[test]
    fn create_funding_transaction_with_outputs_less_than_dust_limit_test() {
        let (pk, pk1) = create_multi_party_pub_keys();

        let offer_inputs = create_txin_vec(Sequence::ZERO);
        let accept_inputs = create_txin_vec(Sequence(1));

        let total_collateral = Amount::from_sat(31415);
        let change = Amount::from_sat(999);

        let offer_change_output = TxOut {
            value: change,
            script_pubkey: ScriptBuf::new(),
        };
        let accept_change_output = TxOut {
            value: change,
            script_pubkey: ScriptBuf::new(),
        };

        let funding_witness_script = make_funding_redeemscript(&pk, &pk1);

        let transaction = create_funding_transaction(
            &funding_witness_script,
            total_collateral,
            &offer_inputs,
            &[1],
            &accept_inputs,
            &[2],
            offer_change_output,
            0,
            accept_change_output,
            1,
            0,
            0,
        );

        assert_eq!(transaction.output[0].value, total_collateral);
        assert_eq!(transaction.output.len(), 1);
    }

    #[test]
    fn create_funding_transaction_serialized_test() {
        let secp = Secp256k1::new();
        let input_amount = Amount::from_sat(5000000000);
        let change = Amount::from_sat(4899999719);
        let total_collateral = Amount::from_sat(200000312);
        let offer_change_address =
            Address::from_str("bcrt1qlgmznucxpdkp5k3ktsct7eh6qrc4tju7ktjukn")
                .unwrap()
                .assume_checked();
        let accept_change_address =
            Address::from_str("bcrt1qvh2dvgjctwh4z5w7sc93u7h4sug0yrdz2lgpqf")
                .unwrap()
                .assume_checked();

        let offer_change_output = TxOut {
            value: change,
            script_pubkey: offer_change_address.script_pubkey(),
        };

        let accept_change_output = TxOut {
            value: change,
            script_pubkey: accept_change_address.script_pubkey(),
        };

        let offer_input = TxIn {
            previous_output: OutPoint {
                txid: Txid::from_str(
                    "83266d6b22a9babf6ee469b88fd0d3a0c690525f7c903aff22ec8ee44214604f",
                )
                .unwrap(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence(0xffffffff),
            witness: Witness::from_slice(&[ScriptBuf::new().to_bytes()]),
        };

        let accept_input = TxIn {
            previous_output: OutPoint {
                txid: Txid::from_str(
                    "bc92a22f07ef23c53af343397874b59f5f8c0eb37753af1d1a159a2177d4bb98",
                )
                .unwrap(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence(0xffffffff),
            witness: Witness::from_slice(&[ScriptBuf::new().to_bytes()]),
        };
        let offer_fund_sk =
            SecretKey::from_str("0000000000000000000000000000000000000000000000000000000000000001")
                .unwrap();
        let offer_fund_pubkey = PublicKey::from_secret_key(&secp, &offer_fund_sk);
        let accept_fund_sk =
            SecretKey::from_str("0000000000000000000000000000000000000000000000000000000000000002")
                .unwrap();
        let accept_fund_pubkey = PublicKey::from_secret_key(&secp, &accept_fund_sk);
        let offer_input_sk =
            SecretKey::from_str("0000000000000000000000000000000000000000000000000000000000000005")
                .unwrap();
        let accept_input_sk =
            SecretKey::from_str("0000000000000000000000000000000000000000000000000000000000000006")
                .unwrap();

        let expected_serialized = "020000000001024F601442E48EEC22FF3A907C5F5290C6A0D3D08FB869E46EBFBAA9226B6D26830000000000FFFFFFFF98BBD477219A151A1DAF5377B30E8C5F9FB574783943F33AC523EF072FA292BC0000000000FFFFFFFF0338C3EB0B000000002200209B984C7BAE3EFDDC3A3F0A20FF81BFE89ED1FE07FF13E562149EE654BED845DBE70F102401000000160014FA3629F3060B6C1A5A365C30BF66FA00F155CB9EE70F10240100000016001465D4D622585BAF5151DE860B1E7AF58710F20DA20247304402207108DE1563AE311F8D4217E1C0C7463386C1A135BE6AF88CBE8D89A3A08D65090220195A2B0140FB9BA83F20CF45AD6EA088BB0C6860C0D4995F1CF1353739CA65A90121022F8BDE4D1A07209355B4A7250A5C5128E88B84BDDC619AB7CBA8D569B240EFE4024730440220048716EAEE918AEBCB1BFCFAF7564E78293A7BB0164D9A7844E42FCEB5AE393C022022817D033C9DB19C5BDCADD49B7587A810B6FC2264158A59665ABA8AB298455B012103FFF97BD5755EEEA420453A14355235D382F6472F8568A18B2F057A146029755600000000";

        let funding_witness_script =
            make_funding_redeemscript(&offer_fund_pubkey, &accept_fund_pubkey);

        let mut fund_tx = create_funding_transaction(
            &funding_witness_script,
            total_collateral,
            &[offer_input],
            &[1],
            &[accept_input],
            &[2],
            offer_change_output,
            0,
            accept_change_output,
            1,
            0,
            0,
        );

        util::sign_p2wpkh_input(
            &secp,
            &offer_input_sk,
            &mut fund_tx,
            0,
            EcdsaSighashType::All,
            input_amount,
        )
        .expect("to be able to sign the input.");

        util::sign_p2wpkh_input(
            &secp,
            &accept_input_sk,
            &mut fund_tx,
            1,
            EcdsaSighashType::All,
            input_amount,
        )
        .expect("to be able to sign the input.");

        let mut writer = Vec::new();
        fund_tx.consensus_encode(&mut writer).unwrap();
        let mut serialized = String::new();
        for x in writer {
            write!(&mut serialized, "{:02X}", x).unwrap();
        }

        assert_eq!(expected_serialized, serialized);
    }

    fn get_p2wpkh_script_pubkey<C: Signing, R: Rng + ?Sized>(
        secp: &Secp256k1<C>,
        rng: &mut R,
    ) -> ScriptBuf {
        let sk = bitcoin::PrivateKey {
            inner: SecretKey::new(rng),
            network: Network::Testnet.into(),
            compressed: true,
        };
        let pk = CompressedPublicKey::from_private_key(secp, &sk).unwrap();
        Address::p2wpkh(&pk, Network::Testnet).script_pubkey()
    }

    fn get_party_params(
        input_amount: Amount,
        collateral: Amount,
        serial_id: Option<u64>,
    ) -> (PartyParams, SecretKey) {
        let secp = Secp256k1::new();
        let mut rng = secp256k1_zkp::rand::thread_rng();
        let fund_privkey = SecretKey::new(&mut rng);
        let serial_id = serial_id.unwrap_or(1);
        (
            PartyParams {
                fund_pubkey: PublicKey::from_secret_key(&secp, &fund_privkey),
                change_script_pubkey: get_p2wpkh_script_pubkey(&secp, &mut rng),
                change_serial_id: serial_id,
                payout_script_pubkey: get_p2wpkh_script_pubkey(&secp, &mut rng),
                payout_serial_id: serial_id,
                input_amount,
                collateral,
                inputs: vec![TxInputInfo {
                    max_witness_len: 108,
                    redeem_script: ScriptBuf::new(),
                    outpoint: OutPoint {
                        txid: Txid::from_str(
                            "5df6e0e2761359d30a8275058e299fcc0381534545f55cf43e41983f5d4c9456",
                        )
                        .unwrap(),
                        vout: serial_id as u32,
                    },
                    serial_id,
                }],
                dlc_inputs: vec![],
            },
            fund_privkey,
        )
    }

    fn payouts() -> Vec<Payout> {
        vec![
            Payout {
                offer: Amount::from_sat(200_000_000),
                accept: Amount::ZERO,
            },
            Payout {
                offer: Amount::ZERO,
                accept: Amount::from_sat(200_000_000),
            },
        ]
    }

    #[test]
    fn get_change_output_and_fees_no_inputs_no_funding() {
        let (party_params, _) = get_party_params(Amount::ZERO, Amount::ZERO, None);

        let total_collateral = Amount::ONE_BTC;

        let (change_out, fund_fee, cet_fee) = party_params
            .get_change_output_and_fees(total_collateral, 4, Amount::ZERO)
            .unwrap();

        assert_eq!(change_out.value, Amount::ZERO);
        assert_eq!(fund_fee, Amount::ZERO);
        assert_eq!(cet_fee, Amount::ZERO);
    }

    #[test]
    fn get_change_output_and_fees_single_funded_vs_dual_funded() {
        let (party_params_single_funded, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, None);

        let total_collateral = Amount::ONE_BTC;

        let (change_out_single_funded, fund_fee_single_funded, cet_fee_single_funded) =
            party_params_single_funded
                .get_change_output_and_fees(total_collateral, 4, Amount::ZERO)
                .unwrap();

        let (party_params_dual_funded, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, None);
        let total_collateral = Amount::ONE_BTC + Amount::ONE_BTC;

        let (change_out_dual_funded, fund_fee_dual_funded, cet_fee_dual_funded) =
            party_params_dual_funded
                .get_change_output_and_fees(total_collateral, 4, Amount::ZERO)
                .unwrap();

        assert!(change_out_single_funded.value < change_out_dual_funded.value);
        assert!(fund_fee_single_funded > fund_fee_dual_funded);
        assert!(cet_fee_single_funded > cet_fee_dual_funded);
    }

    #[test]
    fn single_funded_cet_fee_prices_both_payout_outputs() {
        let fee_rate = 4;
        let (funding_party, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, None);
        let (zero_collateral_party, _) = get_party_params(Amount::ZERO, Amount::ZERO, Some(2));
        let total_collateral = Amount::ONE_BTC;

        let cet_fee = funding_party
            .funding_requirements(
                total_collateral,
                fee_rate,
                Amount::ZERO,
                funding_party.payout_script_pubkey.len(),
                zero_collateral_party.payout_script_pubkey.len(),
                FeeRule::CounterpartyPayout,
            )
            .unwrap()
            .cet_fee;
        let counterparty_cet_fee = zero_collateral_party
            .funding_requirements(
                total_collateral,
                fee_rate,
                Amount::ZERO,
                zero_collateral_party.payout_script_pubkey.len(),
                funding_party.payout_script_pubkey.len(),
                FeeRule::CounterpartyPayout,
            )
            .unwrap()
            .cet_fee;

        // The whole CET, both payout scripts included, is paid by the one
        // party that funds it.
        let full_cet_weight = CET_BASE_WEIGHT
            + funding_party.payout_script_pubkey.len() * 4
            + zero_collateral_party.payout_script_pubkey.len() * 4;
        assert_eq!(
            cet_fee,
            util::weight_to_fee(full_cet_weight, fee_rate).unwrap()
        );
        assert_eq!(counterparty_cet_fee, Amount::ZERO);
    }

    #[test]
    fn dual_funded_cet_fee_ignores_the_counterparty_output() {
        let fee_rate = 4;
        let (party, _) = get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, None);
        let (counterparty, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, Some(2));
        let total_collateral = Amount::ONE_BTC + Amount::ONE_BTC;

        let cet_fee = party
            .funding_requirements(
                total_collateral,
                fee_rate,
                Amount::ZERO,
                party.payout_script_pubkey.len(),
                counterparty.payout_script_pubkey.len(),
                FeeRule::CounterpartyPayout,
            )
            .unwrap()
            .cet_fee;
        let (_, _, legacy_cet_fee) = party
            .get_change_output_and_fees(total_collateral, fee_rate, Amount::ZERO)
            .unwrap();

        // Each party prices half the base weight plus its own payout script.
        let half_cet_weight = CET_BASE_WEIGHT / 2 + party.payout_script_pubkey.len() * 4;
        assert_eq!(
            cet_fee,
            util::weight_to_fee(half_cet_weight, fee_rate).unwrap()
        );
        assert_eq!(cet_fee, legacy_cet_fee);
    }

    #[test]
    fn single_funded_transactions_reserve_the_full_cet_fee() {
        let fee_rate = 4;
        let (offer_params, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, None);
        let (accept_params, _) = get_party_params(Amount::ZERO, Amount::ZERO, Some(2));
        let payouts = vec![
            Payout {
                offer: Amount::ONE_BTC,
                accept: Amount::ZERO,
            },
            Payout {
                offer: Amount::ZERO,
                accept: Amount::ONE_BTC,
            },
        ];

        let transactions = create_dlc_transactions(
            &offer_params,
            &accept_params,
            &payouts,
            100,
            fee_rate,
            0,
            10,
            0,
            0,
        )
        .unwrap();

        let fund_output_value = transactions.get_fund_output().value;
        for cet in &transactions.cets {
            let outputs_value: Amount = cet.output.iter().map(|o| o.value).sum();
            let reserved_fee = fund_output_value - outputs_value;
            // The unsigned CET plus the 2-of-2 witness the base weight assumes.
            let cet_weight = cet.weight().to_wu() as usize
                + (CET_BASE_WEIGHT
                    - Transaction {
                        version: TX_VERSION,
                        lock_time: LockTime::ZERO,
                        input: vec![TxIn::default()],
                        output: vec![TxOut::NULL, TxOut::NULL],
                    }
                    .weight()
                    .to_wu() as usize);
            assert!(
                reserved_fee >= util::weight_to_fee(cet_weight, fee_rate).unwrap(),
                "reserved {} for a CET of {} WU at {} sat/vB",
                reserved_fee,
                cet_weight,
                fee_rate
            );
        }
    }

    fn single_and_dual_funded_params() -> [(PartyParams, PartyParams); 2] {
        let (single_offer, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, None);
        let (single_accept, _) = get_party_params(Amount::ZERO, Amount::ZERO, Some(2));
        let (dual_offer, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, None);
        let (dual_accept, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, Some(2));
        [(single_offer, single_accept), (dual_offer, dual_accept)]
    }

    fn build_with_rule(
        offer_params: &PartyParams,
        accept_params: &PartyParams,
        fee_rule: FeeRule,
    ) -> DlcTransactions {
        build_for_accept_cet_script(
            offer_params,
            accept_params,
            fee_rule,
            accept_params.payout_script_pubkey.len(),
        )
    }

    fn build_for_accept_cet_script(
        offer_params: &PartyParams,
        accept_params: &PartyParams,
        fee_rule: FeeRule,
        accept_cet_script_len: usize,
    ) -> DlcTransactions {
        try_build_for_accept_cet_script(
            offer_params,
            accept_params,
            fee_rule,
            accept_cet_script_len,
        )
        .unwrap()
    }

    fn try_build_for_accept_cet_script(
        offer_params: &PartyParams,
        accept_params: &PartyParams,
        fee_rule: FeeRule,
        accept_cet_script_len: usize,
    ) -> Result<DlcTransactions, Error> {
        let total = offer_params.collateral + accept_params.collateral;
        let payouts = vec![
            Payout {
                offer: total,
                accept: Amount::ZERO,
            },
            Payout {
                offer: Amount::ZERO,
                accept: total,
            },
        ];
        create_dlc_transactions_with_fee_rule(
            offer_params,
            accept_params,
            &payouts,
            100,
            4,
            0,
            10,
            0,
            0,
            fee_rule,
            accept_cet_script_len,
        )
    }

    #[test]
    fn default_fee_rule_is_the_counterparty_payout_rule() {
        let [(offer_params, accept_params), _] = single_and_dual_funded_params();
        let default = build_with_rule(&offer_params, &accept_params, FeeRule::default());
        let payouts = vec![
            Payout {
                offer: Amount::ONE_BTC,
                accept: Amount::ZERO,
            },
            Payout {
                offer: Amount::ZERO,
                accept: Amount::ONE_BTC,
            },
        ];
        let plain =
            create_dlc_transactions(&offer_params, &accept_params, &payouts, 100, 4, 0, 10, 0, 0)
                .unwrap();
        assert_eq!(FeeRule::default(), FeeRule::CounterpartyPayout);
        assert_eq!(default.fund, plain.fund);
    }

    #[test]
    fn own_payout_only_rule_moves_only_a_single_funded_fund_output() {
        let [(single_offer, single_accept), (dual_offer, dual_accept)] =
            single_and_dual_funded_params();

        let current = build_with_rule(&single_offer, &single_accept, FeeRule::CounterpartyPayout);
        let legacy = build_with_rule(&single_offer, &single_accept, FeeRule::OwnPayoutOnly);
        let counterparty_fee = current.get_fund_output().value - legacy.get_fund_output().value;
        let own_weight = CET_BASE_WEIGHT + single_offer.payout_script_pubkey.len() * 4;
        let expected =
            util::weight_to_fee(own_weight + single_accept.payout_script_pubkey.len() * 4, 4)
                .unwrap()
                - util::weight_to_fee(own_weight, 4).unwrap();
        assert_eq!(counterparty_fee, expected);
        assert!(counterparty_fee > Amount::ZERO);
        assert_ne!(current.fund.compute_txid(), legacy.fund.compute_txid());
        let total_out = |tx: &Transaction| tx.output.iter().map(|o| o.value).sum::<Amount>();
        assert_eq!(total_out(&current.fund), total_out(&legacy.fund));

        let current = build_with_rule(&dual_offer, &dual_accept, FeeRule::CounterpartyPayout);
        let legacy = build_with_rule(&dual_offer, &dual_accept, FeeRule::OwnPayoutOnly);
        assert_eq!(current.fund, legacy.fund);
        assert_eq!(current.refund, legacy.refund);
    }

    /// A CET may pay the accepting party a longer script than its own, a
    /// taproot one in place of P2WPKH for instance. Whoever pays for the
    /// accepting party's CET output reserves the fee for the longer script:
    /// the accepting party when both fund, the offering party when it funds
    /// the whole contract.
    #[test]
    fn the_cet_fee_is_reserved_for_the_accepting_partys_longest_script() {
        let [single, dual] = single_and_dual_funded_params();
        for ((offer_params, accept_params), offer_pays) in [(single, true), (dual, false)] {
            let own_len = accept_params.payout_script_pubkey.len();
            let own = build_with_rule(&offer_params, &accept_params, FeeRule::default());
            let longer = build_for_accept_cet_script(
                &offer_params,
                &accept_params,
                FeeRule::default(),
                own_len + 12,
            );

            let (payer, other, base_weight) = if offer_pays {
                let base_weight = CET_BASE_WEIGHT + offer_params.payout_script_pubkey.len() * 4;
                (&offer_params, &accept_params, base_weight)
            } else {
                (&accept_params, &offer_params, CET_BASE_WEIGHT / 2)
            };
            let extra_fee = util::weight_to_fee(base_weight + (own_len + 12) * 4, 4).unwrap()
                - util::weight_to_fee(base_weight + own_len * 4, 4).unwrap();
            assert!(extra_fee > Amount::ZERO);
            assert_eq!(
                longer.get_fund_output().value - own.get_fund_output().value,
                extra_fee
            );
            let change = |tx: &Transaction, params: &PartyParams| {
                tx.output
                    .iter()
                    .find(|output| output.script_pubkey == params.change_script_pubkey)
                    .map(|output| output.value)
            };
            assert_eq!(
                change(&own.fund, payer).unwrap() - change(&longer.fund, payer).unwrap(),
                extra_fee
            );
            assert_eq!(change(&own.fund, other), change(&longer.fund, other));
        }
    }

    /// A party without collateral pays no fee and gets no change, whatever its
    /// inputs hold: here they pay exactly the extra fee, and the funding
    /// transaction keeps only the fund output and the funding party's change.
    #[test]
    fn a_zero_collateral_party_gets_no_change() {
        let extra_fee = Amount::from_sat(10_000);
        let (offer_params, _) =
            get_party_params(Amount::from_sat(150_000_000), Amount::ONE_BTC, None);
        let (accept_params, _) = get_party_params(extra_fee, Amount::ZERO, Some(2));
        let offer = offer_params
            .funding_requirements(
                Amount::ONE_BTC,
                4,
                extra_fee,
                offer_params.payout_script_pubkey.len(),
                accept_params.payout_script_pubkey.len(),
                FeeRule::CounterpartyPayout,
            )
            .unwrap();

        let (fund, funding_witness_script) =
            create_fund_transaction_with_fees(&offer_params, &accept_params, 4, 0, 0, extra_fee)
                .unwrap();

        assert_eq!(fund.input.len(), 2);
        let output = |script_pubkey: &Script| {
            fund.output
                .iter()
                .find(|output| output.script_pubkey == *script_pubkey)
                .map(|output| output.value)
        };
        assert_eq!(fund.output.len(), 2);
        assert_eq!(
            output(&funding_witness_script.to_p2wsh()),
            Some(Amount::ONE_BTC + offer.cet_fee + extra_fee)
        );
        assert_eq!(
            output(&offer_params.change_script_pubkey),
            Some(offer_params.input_amount - offer.required)
        );
        assert_eq!(output(&accept_params.change_script_pubkey), None);
    }

    /// `PartyParams::spliced` drops the ordinary copy of a splice input by its
    /// outpoint and keeps an ordinary input with a witness above P2WPKH's,
    /// which the legacy layout drops. The spliced constructor funds those
    /// inputs, so a splicing party priced on them and funded at exactly that
    /// requirement builds with no change, and one sat less fails with it.
    #[test]
    fn a_splicing_party_is_priced_on_its_spliced_inputs() {
        let (mut offer_params, _) = get_party_params(Amount::ZERO, Amount::ONE_BTC, None);
        let (accept_params, _) = get_party_params(Amount::ZERO, Amount::ZERO, Some(2));
        let splice_amount = Amount::from_sat(50_000_000);
        let splice = dlc_input::DlcInputInfo {
            fund_tx: Transaction {
                version: TX_VERSION,
                lock_time: LockTime::ZERO,
                input: vec![TxIn::default()],
                output: vec![TxOut {
                    value: splice_amount,
                    script_pubkey: make_funding_redeemscript(
                        &offer_params.fund_pubkey,
                        &accept_params.fund_pubkey,
                    )
                    .to_p2wsh(),
                }],
            },
            fund_vout: 0,
            local_fund_pubkey: offer_params.fund_pubkey,
            remote_fund_pubkey: accept_params.fund_pubkey,
            fund_amount: splice_amount,
            max_witness_len: 220,
            input_serial_id: 9,
            contract_id: [1; 32],
        };
        // A splice input is listed both as an ordinary input and a DLC input.
        offer_params.inputs.push(TxInputInfo::from(&splice));
        offer_params.dlc_inputs.push(splice);
        let wide_outpoint = OutPoint {
            txid: Txid::from_byte_array([7; 32]),
            vout: 0,
        };
        offer_params.inputs.push(TxInputInfo {
            outpoint: wide_outpoint,
            max_witness_len: 200,
            redeem_script: ScriptBuf::new(),
            serial_id: 7,
        });
        let serial_ids = |params: PartyParams| {
            assert!(params.dlc_inputs.is_empty());
            params
                .inputs
                .iter()
                .map(|input| input.serial_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(serial_ids(offer_params.legacy_spliced()), vec![1, 9]);

        let spliced = offer_params.spliced();
        assert_eq!(serial_ids(spliced.clone()), vec![1, 7, 9]);
        let required = spliced
            .funding_requirements(
                Amount::ONE_BTC,
                4,
                Amount::ZERO,
                spliced.payout_script_pubkey.len(),
                accept_params.payout_script_pubkey.len(),
                FeeRule::CounterpartyPayout,
            )
            .unwrap()
            .required;

        let payouts = vec![
            Payout {
                offer: Amount::ONE_BTC,
                accept: Amount::ZERO,
            },
            Payout {
                offer: Amount::ZERO,
                accept: Amount::ONE_BTC,
            },
        ];
        let build = |input_amount| {
            create_spliced_dlc_transactions(
                &PartyParams {
                    input_amount,
                    ..offer_params.clone()
                },
                &accept_params,
                &payouts,
                100,
                4,
                0,
                10,
                0,
                0,
            )
        };
        let exact = build(required).unwrap();
        assert_eq!(exact.fund.output.len(), 1);
        assert_eq!(
            exact.fund.input.len(),
            spliced.inputs.len() + accept_params.inputs.len(),
            "the funding transaction spends the splice input once"
        );
        assert!(exact
            .fund
            .input
            .iter()
            .any(|input| input.previous_output == wide_outpoint));
        let one_sat_short = required - Amount::from_sat(1);
        assert!(matches!(
            build(one_sat_short),
            Err(Error::InsufficientFunds { required: r, available })
                if r == required && available == one_sat_short
        ));
    }

    /// Inputs holding exactly what `funding_requirements` asks for build the
    /// contract with nothing left over; one sat less on either side fails with
    /// that side's requirement and what it had.
    #[test]
    fn funding_requirements_are_exactly_sufficient() {
        let one_sat = Amount::from_sat(1);
        for (offer_params, accept_params) in single_and_dual_funded_params() {
            let total = offer_params.collateral + accept_params.collateral;
            for fee_rule in [FeeRule::CounterpartyPayout, FeeRule::OwnPayoutOnly] {
                let requirements = |party: &PartyParams, counterparty: &PartyParams| {
                    party
                        .funding_requirements(
                            total,
                            4,
                            Amount::ZERO,
                            party.payout_script_pubkey.len(),
                            counterparty.payout_script_pubkey.len(),
                            fee_rule,
                        )
                        .unwrap()
                };
                let offer = requirements(&offer_params, &accept_params);
                let accept = requirements(&accept_params, &offer_params);
                let funded = |party: &PartyParams, input_amount| PartyParams {
                    input_amount,
                    ..party.clone()
                };

                let exact = try_build_for_accept_cet_script(
                    &funded(&offer_params, offer.required),
                    &funded(&accept_params, accept.required),
                    fee_rule,
                    accept_params.payout_script_pubkey.len(),
                )
                .unwrap();
                assert_eq!(exact.fund.output.len(), 1, "no change is left over");

                let short_offer = try_build_for_accept_cet_script(
                    &funded(&offer_params, offer.required - one_sat),
                    &funded(&accept_params, accept.required),
                    fee_rule,
                    accept_params.payout_script_pubkey.len(),
                );
                assert!(matches!(
                    short_offer,
                    Err(Error::InsufficientFunds { required, available })
                        if required == offer.required && available == offer.required - one_sat
                ));

                if accept.required > Amount::ZERO {
                    let short_accept = try_build_for_accept_cet_script(
                        &funded(&offer_params, offer.required),
                        &funded(&accept_params, accept.required - one_sat),
                        fee_rule,
                        accept_params.payout_script_pubkey.len(),
                    );
                    assert!(matches!(
                        short_accept,
                        Err(Error::InsufficientFunds { required, available })
                            if required == accept.required
                                && available == accept.required - one_sat
                    ));
                }
            }
        }
    }

    #[test]
    fn get_change_output_and_fees_enough_funds() {
        // Arrange
        let (party_params, _) =
            get_party_params(Amount::from_sat(100000), Amount::from_sat(10000), None);

        // Act
        let total_collateral = Amount::from_sat(100001);
        let (change_out, fund_fee, cet_fee) = party_params
            .get_change_output_and_fees(total_collateral, 4, Amount::ZERO)
            .unwrap();

        // Assert
        assert!(
            change_out.value > Amount::ZERO && fund_fee > Amount::ZERO && cet_fee > Amount::ZERO
        );
    }

    #[test]
    fn get_change_output_and_fees_not_enough_funds() {
        // Arrange
        let (party_params, _) =
            get_party_params(Amount::from_sat(100000), Amount::from_sat(100000), None);

        let total_collateral = Amount::from_sat(100001);
        // Act
        let res = party_params.get_change_output_and_fees(total_collateral, 4, Amount::ZERO);

        // Assert
        assert!(res.is_err());
    }

    #[test]
    fn create_dlc_transactions_no_error() {
        // Arrange
        let (offer_party_params, _) = get_party_params(
            Amount::from_sat(1000000000),
            Amount::from_sat(100000000),
            None,
        );
        let (accept_party_params, _) = get_party_params(
            Amount::from_sat(1000000000),
            Amount::from_sat(100000000),
            None,
        );

        // Act
        let dlc_txs = create_dlc_transactions(
            &offer_party_params,
            &accept_party_params,
            &payouts(),
            100,
            4,
            10,
            10,
            0,
            0,
        )
        .unwrap();

        // Assert
        assert_eq!(10, dlc_txs.fund.lock_time.to_consensus_u32());
        assert_eq!(100, dlc_txs.refund.lock_time.to_consensus_u32());
        assert!(dlc_txs
            .cets
            .iter()
            .all(|x| x.lock_time.to_consensus_u32() == 10));
    }

    #[test]
    fn create_cet_adaptor_sig_is_valid() {
        // Arrange
        let secp = Secp256k1::new();
        let mut rng = secp256k1_zkp::rand::thread_rng();
        let (offer_party_params, offer_fund_sk) = get_party_params(
            Amount::from_sat(1000000000),
            Amount::from_sat(100000000),
            None,
        );
        let (accept_party_params, accept_fund_sk) = get_party_params(
            Amount::from_sat(1000000000),
            Amount::from_sat(100000000),
            None,
        );

        let dlc_txs = create_dlc_transactions(
            &offer_party_params,
            &accept_party_params,
            &payouts(),
            100,
            4,
            10,
            10,
            0,
            0,
        )
        .unwrap();

        let cets = dlc_txs.cets;
        const NB_ORACLES: usize = 3;
        const NB_OUTCOMES: usize = 2;
        const NB_DIGITS: usize = 20;
        let mut oracle_infos: Vec<OracleInfo> = Vec::with_capacity(NB_ORACLES);
        let mut oracle_sks: Vec<Keypair> = Vec::with_capacity(NB_ORACLES);
        let mut oracle_sk_nonce: Vec<Vec<[u8; 32]>> = Vec::with_capacity(NB_ORACLES);
        let mut oracle_sigs: Vec<Vec<SchnorrSignature>> = Vec::with_capacity(NB_ORACLES);
        let messages: Vec<Vec<Vec<_>>> = (0..NB_OUTCOMES)
            .map(|x| {
                (0..NB_ORACLES)
                    .map(|y| {
                        (0..NB_DIGITS)
                            .map(|z| {
                                let tag_hash = bitcoin::hashes::sha256::Hash::hash(
                                    b"DLC/oracle/attestation/v0",
                                );
                                let outcome_hash =
                                    bitcoin::hashes::sha256::Hash::hash(&[(x + y + z) as u8]);
                                let mut hash_engine = bitcoin::hashes::sha256::Hash::engine();
                                hash_engine.input(&tag_hash[..]);
                                hash_engine.input(&tag_hash[..]);
                                hash_engine.input(&outcome_hash[..]);
                                let hash = bitcoin::hashes::sha256::Hash::from_engine(hash_engine);
                                Message::from_digest(hash.to_byte_array())
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect();

        for i in 0..NB_ORACLES {
            let oracle_kp = Keypair::new(&secp, &mut rng);
            let oracle_pubkey = oracle_kp.x_only_public_key().0;
            let mut nonces: Vec<XOnlyPublicKey> = Vec::with_capacity(NB_DIGITS);
            let mut sk_nonces: Vec<[u8; 32]> = Vec::with_capacity(NB_DIGITS);
            oracle_sigs.push(Vec::with_capacity(NB_DIGITS));
            for message in &messages[0][i] {
                let mut sk_nonce = [0u8; 32];
                rng.fill_bytes(&mut sk_nonce);
                let oracle_r_kp = Keypair::from_seckey_slice(&secp, &sk_nonce).unwrap();
                let nonce = XOnlyPublicKey::from_keypair(&oracle_r_kp).0;
                let sig =
                    secp_utils::schnorrsig_sign_with_nonce(&secp, message, &oracle_kp, &sk_nonce);
                oracle_sigs[i].push(sig);
                nonces.push(nonce);
                sk_nonces.push(sk_nonce);
            }
            oracle_infos.push(OracleInfo {
                public_key: oracle_pubkey,
                nonces,
            });
            oracle_sk_nonce.push(sk_nonces);
            oracle_sks.push(oracle_kp);
        }

        let funding_witness_script = make_funding_redeemscript(
            &offer_party_params.fund_pubkey,
            &accept_party_params.fund_pubkey,
        );
        let fund_output_value = dlc_txs.fund.output[0].value;

        // Act
        let cet_sigs = create_cet_adaptor_sigs_from_oracle_info(
            &secp,
            &cets,
            &oracle_infos,
            &offer_fund_sk,
            &funding_witness_script,
            fund_output_value,
            &messages,
        )
        .unwrap();

        let sign_res = sign_cet(
            &secp,
            &mut cets[0].clone(),
            &cet_sigs[0],
            &oracle_sigs,
            &accept_fund_sk,
            &offer_party_params.fund_pubkey,
            &funding_witness_script,
            fund_output_value,
        );

        let adaptor_secret = signatures_to_secret(&oracle_sigs).unwrap();
        let adapted_sig = cet_sigs[0].decrypt(&adaptor_secret).unwrap();

        // Assert
        assert!(cet_sigs
            .iter()
            .enumerate()
            .all(|(i, x)| verify_cet_adaptor_sig_from_oracle_info(
                &secp,
                x,
                &cets[i],
                &oracle_infos,
                &offer_party_params.fund_pubkey,
                &funding_witness_script,
                fund_output_value,
                &messages[i],
            )
            .is_ok()));
        sign_res.expect("Error signing CET");
        verify_tx_input_sig(
            &secp,
            &adapted_sig,
            &cets[0],
            0,
            &funding_witness_script,
            fund_output_value,
            &offer_party_params.fund_pubkey,
        )
        .expect("Invalid decrypted adaptor signature");
    }

    #[test]
    fn input_output_ordering_test() {
        struct OrderingCase {
            serials: [u64; 3],
            expected_input_order: [usize; 2],
            expected_fund_output_order: [usize; 3],
            expected_payout_order: [usize; 2],
        }

        let cases = vec![
            OrderingCase {
                serials: [0, 1, 2],
                expected_input_order: [0, 1],
                expected_fund_output_order: [0, 1, 2],
                expected_payout_order: [0, 1],
            },
            OrderingCase {
                serials: [1, 0, 2],
                expected_input_order: [0, 1],
                expected_fund_output_order: [1, 0, 2],
                expected_payout_order: [0, 1],
            },
            OrderingCase {
                serials: [2, 0, 1],
                expected_input_order: [0, 1],
                expected_fund_output_order: [2, 0, 1],
                expected_payout_order: [0, 1],
            },
            OrderingCase {
                serials: [2, 1, 0],
                expected_input_order: [1, 0],
                expected_fund_output_order: [2, 1, 0],
                expected_payout_order: [1, 0],
            },
        ];

        for case in cases {
            let (offer_party_params, _) = get_party_params(
                Amount::from_sat(1000000000),
                Amount::from_sat(100000000),
                Some(case.serials[1]),
            );
            let (accept_party_params, _) = get_party_params(
                Amount::from_sat(1000000000),
                Amount::from_sat(100000000),
                Some(case.serials[2]),
            );

            let dlc_txs = create_dlc_transactions(
                &offer_party_params,
                &accept_party_params,
                &[Payout {
                    offer: Amount::from_sat(100000000),
                    accept: Amount::from_sat(100000000),
                }],
                100,
                4,
                10,
                10,
                case.serials[0],
                0,
            )
            .unwrap();

            // Check that fund inputs are in correct order
            assert!(
                dlc_txs.fund.input[case.expected_input_order[0]].previous_output
                    == offer_party_params.inputs[0].outpoint
            );
            assert!(
                dlc_txs.fund.input[case.expected_input_order[1]].previous_output
                    == accept_party_params.inputs[0].outpoint
            );

            // Check that fund output are in correct order
            assert!(
                dlc_txs.fund.output[case.expected_fund_output_order[0]].script_pubkey
                    == dlc_txs.funding_witness_script.to_p2wsh()
            );
            assert!(
                dlc_txs.fund.output[case.expected_fund_output_order[1]].script_pubkey
                    == offer_party_params.change_script_pubkey
            );
            assert!(
                dlc_txs.fund.output[case.expected_fund_output_order[2]].script_pubkey
                    == accept_party_params.change_script_pubkey
            );

            // Check payout output ordering
            assert!(
                dlc_txs.cets[0].output[case.expected_payout_order[0]].script_pubkey
                    == offer_party_params.payout_script_pubkey
            );
            assert!(
                dlc_txs.cets[0].output[case.expected_payout_order[1]].script_pubkey
                    == accept_party_params.payout_script_pubkey
            );

            crate::util::get_output_for_script_pubkey(
                &dlc_txs.fund,
                &dlc_txs.funding_witness_script.to_p2wsh(),
            )
            .expect("Could not find fund output");
        }
    }

    #[test]
    fn refund_to_accepter_flag_redirects_all_funds() {
        let secp = Secp256k1::new();
        let mut rng = secp256k1_zkp::rand::thread_rng();

        let offer_collateral = Amount::from_sat(100000000);
        let accept_collateral = Amount::ZERO;
        let total_collateral = offer_collateral + accept_collateral;

        let (offer_party_params, _) =
            get_party_params(Amount::from_sat(1000000000), offer_collateral, None);

        let accept_fund_privkey = SecretKey::new(&mut rng);
        let accept_party_params = PartyParams {
            fund_pubkey: PublicKey::from_secret_key(&secp, &accept_fund_privkey),
            change_script_pubkey: get_p2wpkh_script_pubkey(&secp, &mut rng),
            change_serial_id: 2,
            payout_script_pubkey: get_p2wpkh_script_pubkey(&secp, &mut rng),
            payout_serial_id: 2,
            input_amount: Amount::ZERO,
            collateral: accept_collateral,
            inputs: vec![],
            dlc_inputs: vec![],
        };

        let dlc_txs = create_dlc_transactions(
            &offer_party_params,
            &accept_party_params,
            &[Payout {
                offer: total_collateral,
                accept: Amount::ZERO,
            }],
            100,
            4,
            10,
            10,
            0,
            REFUND_TO_ACCEPTER_FLAG,
        )
        .unwrap();

        let refund_tx = &dlc_txs.refund;

        assert_eq!(
            refund_tx.output.len(),
            1,
            "Refund TX should have exactly one output when flag is set"
        );
        assert_eq!(
            refund_tx.output[0].value, total_collateral,
            "The single output should receive total collateral"
        );
        assert_eq!(
            refund_tx.output[0].script_pubkey, accept_party_params.payout_script_pubkey,
            "Output should pay to the accepter's payout SPK"
        );
    }

    #[test]
    fn funding_witnesses_verify_for_each_supported_coin() {
        use bitcoin::key::TapTweak;

        let secp = Secp256k1::new();
        let secret_key = |byte| SecretKey::from_slice(&[byte; 32]).unwrap();
        let p2wpkh = |secret_key: &SecretKey| {
            let public_key = CompressedPublicKey(PublicKey::from_secret_key(&secp, secret_key));
            ScriptBuf::new_p2wpkh(&public_key.wpubkey_hash())
        };
        let (native, wrapped) = (secret_key(1), secret_key(2));
        let taproot = Keypair::from_secret_key(&secp, &secret_key(3));
        let wrapped_program = p2wpkh(&wrapped);
        let prevouts = vec![
            TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: p2wpkh(&native),
            },
            TxOut {
                value: Amount::from_sat(20_000),
                script_pubkey: wrapped_program.to_p2sh(),
            },
            TxOut {
                value: Amount::from_sat(30_000),
                script_pubkey: ScriptBuf::new_p2tr(&secp, taproot.x_only_public_key().0, None),
            },
        ];
        let inputs: Vec<TxInputInfo> = (0..3u8)
            .map(|i| TxInputInfo {
                outpoint: OutPoint::new(Txid::from_byte_array([i + 1; 32]), 0),
                max_witness_len: 108,
                redeem_script: if i == 1 {
                    wrapped_program.clone()
                } else {
                    ScriptBuf::new()
                },
                serial_id: i as u64,
            })
            .collect();
        let fund_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: inputs
                .iter()
                .map(|input| TxIn {
                    previous_output: input.outpoint,
                    script_sig: util::redeem_script_to_script_sig(&input.redeem_script).unwrap(),
                    ..Default::default()
                })
                .collect(),
            output: vec![TxOut {
                value: Amount::from_sat(55_000),
                script_pubkey: ScriptBuf::new(),
            }],
        };
        let ecdsa_witness = |secret_key: &SecretKey, index: usize| {
            util::get_witness_for_p2wpkh_input(
                &secp,
                secret_key,
                &fund_tx,
                index,
                EcdsaSighashType::All,
                prevouts[index].value,
            )
            .unwrap()
        };
        let taproot_witness = |sighash_type| {
            let sighash = SighashCache::new(&fund_tx)
                .taproot_key_spend_signature_hash(2, &Prevouts::All(&prevouts), sighash_type)
                .unwrap();
            let signature = secp.sign_schnorr_no_aux_rand(
                &Message::from_digest(sighash.to_byte_array()),
                &taproot.tap_tweak(&secp, None).to_keypair(),
            );
            let signature = bitcoin::taproot::Signature {
                signature,
                sighash_type,
            };
            Witness::from_slice(&[signature.to_vec()])
        };
        let verify = |tx: &Transaction, index: usize, prevouts: &[TxOut], witness: &Witness| {
            verify_funding_witness(&secp, tx, index, &inputs[index], prevouts, witness)
        };

        verify(&fund_tx, 0, &prevouts, &ecdsa_witness(&native, 0)).unwrap();
        verify(&fund_tx, 1, &prevouts, &ecdsa_witness(&wrapped, 1)).unwrap();
        verify(
            &fund_tx,
            2,
            &prevouts,
            &taproot_witness(TapSighashType::Default),
        )
        .unwrap();
        verify(
            &fund_tx,
            2,
            &prevouts,
            &taproot_witness(TapSighashType::All),
        )
        .unwrap();

        // The default sighash type is the 64-byte signature. The same
        // signature with an explicit 0x00 hash byte verifies against the same
        // digest, but BIP-341 rejects it.
        let default_witness = taproot_witness(TapSighashType::Default);
        let default_signature = default_witness.nth(0).unwrap();
        assert_eq!(default_signature.len(), 64);
        let mut with_zero_byte = default_signature.to_vec();
        with_zero_byte.push(0x00);
        assert!(matches!(
            verify(
                &fund_tx,
                2,
                &prevouts,
                &Witness::from_slice(&[with_zero_byte])
            ),
            Err(Error::InvalidArgument(_))
        ));

        // A Taproot signature that commits to less than the whole transaction
        // is valid on chain but would let the coin move into another one.
        assert!(matches!(
            verify(
                &fund_tx,
                2,
                &prevouts,
                &taproot_witness(TapSighashType::None)
            ),
            Err(Error::InvalidArgument(_))
        ));

        // The SegWit signature hash does not cover script signatures, so the
        // same witnesses stay valid signatures while the spend itself breaks:
        // a wrapped coin without, or with the wrong, redeem script push, and a
        // native coin with any script signature at all.
        let with_script_sig = |index: usize, script_sig: ScriptBuf| {
            let mut tx = fund_tx.clone();
            tx.input[index].script_sig = script_sig;
            tx
        };
        let wrong_push = util::redeem_script_to_script_sig(&p2wpkh(&native)).unwrap();
        for (index, script_sig, witness) in [
            (1, ScriptBuf::new(), ecdsa_witness(&wrapped, 1)),
            (1, wrong_push.clone(), ecdsa_witness(&wrapped, 1)),
            (0, wrong_push.clone(), ecdsa_witness(&native, 0)),
            (2, wrong_push, taproot_witness(TapSighashType::Default)),
        ] {
            assert!(matches!(
                verify(
                    &with_script_sig(index, script_sig),
                    index,
                    &prevouts,
                    &witness
                ),
                Err(Error::InvalidArgument(_))
            ));
        }

        // A valid witness one byte over the size its input declared pays less
        // than the fee rate the funding fee was computed for.
        let witness = ecdsa_witness(&native, 0);
        let mut short_bound = inputs[0].clone();
        short_bound.max_witness_len = witness.size() - 1;
        assert!(matches!(
            verify_funding_witness(&secp, &fund_tx, 0, &short_bound, &prevouts, &witness),
            Err(Error::WitnessTooLong { witness_len, max_witness_len })
                if witness_len == witness.size() && max_witness_len == witness.size() - 1
        ));

        // A coin whose script cannot be checked is reported as such: neither
        // valid nor invalid. A Taproot script-path spend is one of them.
        let mut unsupported = prevouts.clone();
        unsupported[0].script_pubkey =
            ScriptBuf::new_p2wsh(&bitcoin::WScriptHash::from_byte_array([9; 32]));
        assert!(matches!(
            verify(&fund_tx, 0, &unsupported, &ecdsa_witness(&native, 0)),
            Err(Error::UnsupportedScriptType)
        ));
        assert!(matches!(
            verify(
                &fund_tx,
                2,
                &prevouts,
                &Witness::from_slice(&[vec![0x51], vec![0xc0; 33]])
            ),
            Err(Error::UnsupportedScriptType)
        ));
    }
}
