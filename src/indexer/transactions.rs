//! Transaction parsing logic using zebra-chain
//!
//! Uses zebra-chain's native deserialization for proper parsing of all tx versions.

use std::io::Cursor;
use zebra_chain::serialization::ZcashDeserialize;
use zebra_chain::transaction::Transaction as ZebraTransaction;
use crate::config::Network;
use crate::models::{Transaction, TransparentInput, TransparentOutput};

/// Transaction parser using zebra-chain
pub struct TransactionParser;

impl TransactionParser {
    /// Get address version prefixes for the given network
    fn addr_prefixes(network: Network) -> ([u8; 2], [u8; 2]) {
        match network {
            Network::Mainnet => ([0x1C, 0xB8], [0x1C, 0xBD]), // t1, t3
            Network::Testnet | Network::Crosslink => ([0x1D, 0x25], [0x1C, 0xBA]), // tm, t2
        }
    }

    /// Parse a raw transaction from bytes using zebra-chain
    pub fn parse(raw: &[u8], block_height: u32, block_hash: &str, network: Network) -> Result<Transaction, String> {
        // Use zebra-chain to deserialize
        let mut cursor = Cursor::new(raw);
        let zebra_tx = ZebraTransaction::zcash_deserialize(&mut cursor)
            .map_err(|e| format!("Failed to deserialize transaction: {:?}", e))?;

        // Convert to our Transaction type
        Self::from_zebra_tx(zebra_tx, block_height, block_hash, raw.len(), network)
    }

    /// Convert zebra-chain Transaction to our Transaction model
    fn from_zebra_tx(
        tx: ZebraTransaction,
        block_height: u32,
        block_hash: &str,
        size: usize,
        network: Network,
    ) -> Result<Transaction, String> {
        use zebra_chain::transaction::Transaction::*;

        // Get txid
        let txid = tx.hash().to_string();

        // Extract data based on transaction version
        let (version, lock_time_raw, expiry_height_raw): (i32, u32, Option<u32>) = match &tx {
            V1 { .. } => (1, 0, None),
            V2 { .. } => (2, 0, None),
            V3 { expiry_height, .. } => (3, 0, Some(expiry_height.0)),
            V4 { expiry_height, .. } => (4, 0, Some(expiry_height.0)),
            V5 { expiry_height, .. } => (5, 0, Some(expiry_height.0)),
            V6 { expiry_height, .. } => (6, 0, Some(expiry_height.0)),
            VCrosslink { expiry_height, .. } => (7, 0, Some(expiry_height.0)),
        };

        // Get transparent inputs/outputs
        let inputs = tx.inputs();
        let outputs = tx.outputs();

        // Parse transparent inputs
        let mut vin: Vec<TransparentInput> = Vec::new();
        let mut transparent_value_in: i64 = 0;
        let mut is_coinbase = false;

        for (i, input) in inputs.iter().enumerate() {
            use zebra_chain::transparent::Input;
            match input {
                Input::Coinbase { .. } => {
                    is_coinbase = true;
                    vin.push(TransparentInput {
                        txid: "0".repeat(64),
                        vout: 0xFFFFFFFF,
                        address: None,
                        value: None,
                        is_coinbase: true,
                        script_sig: None,
                    });
                }
                Input::PrevOut { outpoint, unlock_script, .. } => {
                    vin.push(TransparentInput {
                        txid: outpoint.hash.to_string(),
                        vout: outpoint.index,
                        address: None, // Would need UTXO lookup
                        value: None,   // Would need UTXO lookup
                        is_coinbase: false,
                        script_sig: Some(hex::encode(unlock_script.as_raw_bytes())),
                    });
                }
            }
        }

        // Parse transparent outputs
        let mut vout: Vec<TransparentOutput> = Vec::new();
        let mut transparent_value_out: i64 = 0;

        for (n, output) in outputs.iter().enumerate() {
            let value_zat = i64::from(output.value);
            transparent_value_out += value_zat;

            // Try to get address from lock script
            let (address, script_type) = Self::parse_output_script(&output.lock_script, network);

            vout.push(TransparentOutput {
                n: n as u32,
                value: value_zat,
                address,
                script_type,
                script_pub_key: Some(hex::encode(output.lock_script.as_raw_bytes())),
            });
        }

        // Get shielded data
        let (joinsplit_count, sapling_spends, sapling_outputs, orchard_actions) = match &tx {
            V1 { .. } | V2 { .. } => (0, 0, 0, 0),
            V3 { joinsplit_data, .. } => {
                let js_count = joinsplit_data.as_ref().map(|d| d.joinsplits().count()).unwrap_or(0);
                (js_count as u16, 0, 0, 0)
            }
            V4 { joinsplit_data, sapling_shielded_data, .. } => {
                let js_count = joinsplit_data.as_ref().map(|d| d.joinsplits().count()).unwrap_or(0);
                let (spends, outputs) = sapling_shielded_data.as_ref()
                    .map(|d| (d.spends().count(), d.outputs().count()))
                    .unwrap_or((0, 0));
                (js_count as u16, spends as u16, outputs as u16, 0)
            }
            V5 { sapling_shielded_data, orchard_shielded_data, .. } => {
                let (spends, outputs) = sapling_shielded_data.as_ref()
                    .map(|d| (d.spends().count(), d.outputs().count()))
                    .unwrap_or((0, 0));
                let actions = orchard_shielded_data.as_ref()
                    .map(|d| d.actions.len())
                    .unwrap_or(0);
                (0, spends as u16, outputs as u16, actions as u16)
            }
            V6 { sapling_shielded_data, orchard_shielded_data, .. }
            | VCrosslink { sapling_shielded_data, orchard_shielded_data, .. } => {
                let (spends, outputs) = sapling_shielded_data.as_ref()
                    .map(|d| (d.spends().count(), d.outputs().count()))
                    .unwrap_or((0, 0));
                let actions = orchard_shielded_data.as_ref()
                    .map(|d| d.data().actions.len())
                    .unwrap_or(0);
                (0, spends as u16, outputs as u16, actions as u16)
            }
        };

        // Get value balances
        let sapling_value_balance: i64 = match &tx {
            V4 { sapling_shielded_data, .. } => {
                sapling_shielded_data.as_ref()
                    .map(|d| i64::from(d.value_balance))
                    .unwrap_or(0)
            }
            V5 { sapling_shielded_data, .. }
            | V6 { sapling_shielded_data, .. }
            | VCrosslink { sapling_shielded_data, .. } => {
                sapling_shielded_data.as_ref()
                    .map(|d| i64::from(d.value_balance))
                    .unwrap_or(0)
            }
            _ => 0,
        };

        let orchard_value_balance: i64 = match &tx {
            V5 { orchard_shielded_data, .. } => {
                orchard_shielded_data.as_ref()
                    .map(|d| i64::from(d.value_balance))
                    .unwrap_or(0)
            }
            V6 { orchard_shielded_data, .. }
            | VCrosslink { orchard_shielded_data, .. } => {
                orchard_shielded_data.as_ref()
                    .map(|d| i64::from(d.data().value_balance))
                    .unwrap_or(0)
            }
            _ => 0,
        };

        let (ironwood_actions, ironwood_value_balance) = match &tx {
            V6 { ironwood_shielded_data, .. } | VCrosslink { ironwood_shielded_data, .. } => {
                ironwood_shielded_data.as_ref()
                    .map(|d| (d.data().actions.len() as u16, i64::from(d.data().value_balance)))
                    .unwrap_or((0, 0))
            }
            _ => (0, 0),
        };
        // These are the native v14 staking pool signs: create locks value,
        // withdraw releases value, reward conversion has net zero balance.
        let staking_value_balance = match tx.staking_action() {
            Some(action) => {
                use zcash_primitives::transaction::StakingActionKind;
                let amount = i64::try_from(action.amount_zats()).map_err(|_| "staking amount exceeds signed zatoshi range")?;
                match action.kind() {
                    StakingActionKind::CreateNewDelegationBond => -amount,
                    StakingActionKind::WithdrawDelegationBond => amount,
                    _ => 0,
                }
            }
            None => 0,
        };

        // Calculate fee (for non-coinbase)
        let fee = if is_coinbase {
            None
        } else {
            // Fee = transparent_in + shielded_in - transparent_out - shielded_out
            // For now, we'd need UTXO values for transparent_in
            None
        };

        let (staking_action_type, staking_bond_key, staking_delegatee, staking_amount_zats) =
            Self::extract_staking_action(&tx);

        Ok(Transaction {
            txid,
            block_height,
            block_hash: block_hash.to_string(),
            version,
            lock_time: lock_time_raw,
            expiry_height: expiry_height_raw,
            size: size as u32,
            vin_count: vin.len() as u16,
            vout_count: vout.len() as u16,
            transparent_value_in,
            transparent_value_out,
            joinsplit_count,
            sapling_spends,
            sapling_outputs,
            orchard_actions,
            ironwood_actions,
            sapling_value_balance,
            orchard_value_balance,
            ironwood_value_balance,
            staking_value_balance,
            fee,
            staking_action_type,
            staking_bond_key,
            staking_delegatee,
            staking_amount_zats,
            vin,
            vout,
        })
    }

    /// Extract Crosslink staking action (VCrosslink txs only).
    /// Returns (kind_name, bond_key_hex, target_finalizer_hex, amount_zats).
    /// Skips Null actions — treats them as "not a staking tx".
    fn extract_staking_action(
        tx: &ZebraTransaction,
    ) -> (Option<String>, Option<String>, Option<String>, Option<u64>) {
        let Some(action) = tx.staking_action() else {
            return (None, None, None, None);
        };
        Self::staking_action_fields(action)
    }

    fn staking_action_fields(
        action: &zcash_primitives::transaction::StakingAction,
    ) -> (Option<String>, Option<String>, Option<String>, Option<u64>) {
        use zcash_primitives::transaction::StakingActionKind;
        let kind_name = match action.kind() {
            StakingActionKind::Null => return (None, None, None, None),
            StakingActionKind::CreateNewDelegationBond => "CreateNewDelegationBond",
            StakingActionKind::BeginDelegationUnbonding => "BeginDelegationUnbonding",
            StakingActionKind::WithdrawDelegationBond => "WithdrawDelegationBond",
            StakingActionKind::RetargetDelegationBond => "RetargetDelegationBond",
            StakingActionKind::ConvertFinalizerRewardToDelegationBond => {
                "ConvertFinalizerRewardToDelegationBond"
            }
        };

        // v14 carries a typed action; every variant exposes its unique bond key.
        let bond_key = Some(hex::encode(action.bond_key().0));

        // Create, retarget and reward conversion identify the receiving finalizer.
        let delegatee = match action.kind() {
            StakingActionKind::CreateNewDelegationBond
            | StakingActionKind::RetargetDelegationBond
            | StakingActionKind::ConvertFinalizerRewardToDelegationBond => Some(hex::encode(action.target_finalizer_pk().0)),
            _ => None,
        };

        // Preserve the exact amount for every action that carries one, including conversion.
        let amount = match action.kind() {
            StakingActionKind::CreateNewDelegationBond
            | StakingActionKind::WithdrawDelegationBond
            | StakingActionKind::ConvertFinalizerRewardToDelegationBond => Some(action.amount_zats()),
            _ => None,
        };

        (Some(kind_name.to_string()), bond_key, delegatee, amount)
    }

    /// Parse output script to get address and type
    fn parse_output_script(script: &zebra_chain::transparent::Script, network: Network) -> (Option<String>, String) {
        let bytes = script.as_raw_bytes();

        if bytes.is_empty() {
            return (None, "empty".to_string());
        }

        let (p2pkh_prefix, p2sh_prefix) = Self::addr_prefixes(network);

        // P2PKH: OP_DUP OP_HASH160 <20 bytes> OP_EQUALVERIFY OP_CHECKSIG
        if bytes.len() == 25
            && bytes[0] == 0x76  // OP_DUP
            && bytes[1] == 0xa9  // OP_HASH160
            && bytes[2] == 0x14  // Push 20 bytes
            && bytes[23] == 0x88 // OP_EQUALVERIFY
            && bytes[24] == 0xac // OP_CHECKSIG
        {
            let hash = &bytes[3..23];
            let address = Self::encode_address(&p2pkh_prefix, hash);
            return (Some(address), "pubkeyhash".to_string());
        }

        // P2SH: OP_HASH160 <20 bytes> OP_EQUAL
        if bytes.len() == 23
            && bytes[0] == 0xa9  // OP_HASH160
            && bytes[1] == 0x14  // Push 20 bytes
            && bytes[22] == 0x87 // OP_EQUAL
        {
            let hash = &bytes[2..22];
            let address = Self::encode_address(&p2sh_prefix, hash);
            return (Some(address), "scripthash".to_string());
        }

        // OP_RETURN
        if !bytes.is_empty() && bytes[0] == 0x6a {
            return (None, "nulldata".to_string());
        }

        (None, "nonstandard".to_string())
    }

    /// Encode address with Base58Check
    fn encode_address(prefix: &[u8], hash: &[u8]) -> String {
        use sha2::{Sha256, Digest};

        let mut data = Vec::with_capacity(prefix.len() + hash.len() + 4);
        data.extend_from_slice(prefix);
        data.extend_from_slice(hash);

        // Checksum
        let first = Sha256::digest(&data);
        let second = Sha256::digest(&first);
        data.extend_from_slice(&second[0..4]);

        bs58::encode(&data).into_string()
    }

    /// Resolve input addresses and values by looking up previous outputs
    /// This mutates the transaction in place, and calculates the fee
    pub fn resolve_inputs(tx: &mut Transaction, zebra: &crate::db::ZebraState) {
        // Skip coinbase - no inputs to resolve, no fee
        if tx.vin.iter().any(|v| v.is_coinbase) {
            tx.fee = None;
            return;
        }

        for input in tx.vin.iter_mut() {
            // Look up the previous output
            match zebra.get_prev_output(&input.txid, input.vout) {
                Ok((value, address)) => {
                    input.value = Some(value);
                    input.address = address;
                }
                Err(_e) => {
                    // Previous output not found (might be from before our indexed range)
                    // This is normal during partial backfills
                }
            }
        }

        // Recalculate transparent_value_in
        tx.transparent_value_in = tx.vin.iter()
            .filter_map(|v| v.value)
            .sum();

        // Calculate fee:
        // fee = transparent_in + shielded_value_balance - transparent_out
        // where shielded_value_balance = sapling_value_balance + orchard_value_balance
        // (positive value_balance means ZEC leaving shielded pool = more inputs)
        let shielded_value_balance = tx.sapling_value_balance + tx.orchard_value_balance;
        let fee = tx.transparent_value_in + shielded_value_balance - tx.transparent_value_out;

        // Fee should always be positive (or zero for edge cases)
        tx.fee = if fee >= 0 { Some(fee) } else { None };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_primitives::bft::{BondKey, BondSalt, BondSignature, PubKeyID, TMSig};

    #[test]
    fn v14_crosslink_wire_transaction_round_trips_through_native_parser() {
        use zebra_chain::serialization::ZcashSerialize;
        let tx = ZebraTransaction::VCrosslink {
            network_upgrade: zebra_chain::parameters::NetworkUpgrade::Nu6_3,
            lock_time: zebra_chain::transaction::LockTime::Height(zebra_chain::block::Height(0)),
            expiry_height: zebra_chain::block::Height(40_000),
            inputs: vec![], outputs: vec![], sapling_shielded_data: None,
            orchard_shielded_data: None, ironwood_shielded_data: None,
            staking_action: Some(zcash_primitives::transaction::StakingAction::BeginDelegationUnbonding {
                unique_pubkey: BondKey([4; 32]), signature: BondSignature([0; 64]), spends: None,
            }),
        };
        let bytes = tx.zcash_serialize_to_vec().unwrap();
        let parsed = TransactionParser::parse(&bytes, 31_104, "fixture", Network::Crosslink).unwrap();
        assert_eq!(parsed.version, 7);
        assert_eq!(parsed.staking_bond_key, Some(hex::encode([4; 32])));
        assert_eq!(parsed.staking_action_type.as_deref(), Some("BeginDelegationUnbonding"));
        assert_eq!(parsed.staking_value_balance, 0);
        assert_eq!(parsed.ironwood_actions, 0);
    }

    #[test]
    fn v16_featurenet_upgrade1_transaction_round_trips_through_native_parser() {
        // v15/v16 activate FeaturenetUpgrade1 at PoW height 55,296. Its new
        // consensus branch id must parse, or the indexer halts at that height.
        use zebra_chain::serialization::ZcashSerialize;
        let tx = ZebraTransaction::VCrosslink {
            network_upgrade: zebra_chain::parameters::NetworkUpgrade::FeaturenetUpgrade1,
            lock_time: zebra_chain::transaction::LockTime::Height(zebra_chain::block::Height(0)),
            expiry_height: zebra_chain::block::Height(60_000),
            inputs: vec![], outputs: vec![], sapling_shielded_data: None,
            orchard_shielded_data: None, ironwood_shielded_data: None,
            staking_action: Some(zcash_primitives::transaction::StakingAction::BeginDelegationUnbonding {
                unique_pubkey: BondKey([5; 32]), signature: BondSignature([0; 64]), spends: None,
            }),
        };
        let bytes = tx.zcash_serialize_to_vec().unwrap();
        let parsed = TransactionParser::parse(&bytes, 55_296, "fixture", Network::Crosslink).unwrap();
        assert_eq!(parsed.version, 7);
        assert_eq!(parsed.staking_bond_key, Some(hex::encode([5; 32])));
        assert_eq!(parsed.staking_action_type.as_deref(), Some("BeginDelegationUnbonding"));
    }

    #[test]
    fn v18_featurenet_upgrade2_transaction_round_trips_through_native_parser() {
        // v17/v18 activate FeaturenetUpgrade2 at PoW height 165,000 with a new
        // consensus branch id; a v16 parser pin halts the indexer there.
        use zebra_chain::serialization::ZcashSerialize;
        let tx = ZebraTransaction::VCrosslink {
            network_upgrade: zebra_chain::parameters::NetworkUpgrade::FeaturenetUpgrade2,
            lock_time: zebra_chain::transaction::LockTime::Height(zebra_chain::block::Height(0)),
            expiry_height: zebra_chain::block::Height(170_000),
            inputs: vec![], outputs: vec![], sapling_shielded_data: None,
            orchard_shielded_data: None, ironwood_shielded_data: None,
            staking_action: Some(zcash_primitives::transaction::StakingAction::WithdrawDelegationBond {
                amount_zats: 1_250_000_001, unique_pubkey: BondKey([6; 32]), signature: BondSignature([0; 64]), spends: None,
            }),
        };
        let bytes = tx.zcash_serialize_to_vec().unwrap();
        let parsed = TransactionParser::parse(&bytes, 165_000, "fixture", Network::Crosslink).unwrap();
        assert_eq!(parsed.version, 7);
        assert_eq!(parsed.staking_bond_key, Some(hex::encode([6; 32])));
        assert_eq!(parsed.staking_action_type.as_deref(), Some("WithdrawDelegationBond"));
        assert_eq!(parsed.staking_amount_zats, Some(1_250_000_001));
        assert_eq!(parsed.staking_value_balance, 1_250_000_001);
    }

    #[test]
    fn v18_featurenet_upgrade3_spending_unbond_parses_as_unbonding() {
        // From FeaturenetUpgrade3 (PoW 189,000) actions on an existing bond carry
        // the spent bond version under a new wire tag; the kind is unchanged.
        use zebra_chain::serialization::ZcashSerialize;
        let tx = ZebraTransaction::VCrosslink {
            network_upgrade: zebra_chain::parameters::NetworkUpgrade::FeaturenetUpgrade3,
            lock_time: zebra_chain::transaction::LockTime::Height(zebra_chain::block::Height(0)),
            expiry_height: zebra_chain::block::Height(190_000),
            inputs: vec![], outputs: vec![], sapling_shielded_data: None,
            orchard_shielded_data: None, ironwood_shielded_data: None,
            staking_action: Some(zcash_primitives::transaction::StakingAction::BeginDelegationUnbonding {
                unique_pubkey: BondKey([7; 32]), signature: BondSignature([0; 64]), spends: Some(zcash_primitives::transaction::TxId::from_bytes([8; 32])),
            }),
        };
        let bytes = tx.zcash_serialize_to_vec().unwrap();
        let parsed = TransactionParser::parse(&bytes, 189_000, "fixture", Network::Crosslink).unwrap();
        assert_eq!(parsed.version, 7);
        assert_eq!(parsed.staking_bond_key, Some(hex::encode([7; 32])));
        assert_eq!(parsed.staking_action_type.as_deref(), Some("BeginDelegationUnbonding"));
        assert_eq!(parsed.staking_amount_zats, None);
        assert_eq!(parsed.staking_value_balance, 0);
    }

    #[test]
    fn v21_featurenet_upgrade4_transaction_round_trips_through_native_parser() {
        // v19+ activate FeaturenetUpgrade4 at PoW height 213,000 (branch
        // 0x464e5534); a v18 parser pin halts the indexer there.
        use zebra_chain::serialization::ZcashSerialize;
        let tx = ZebraTransaction::VCrosslink {
            network_upgrade: zebra_chain::parameters::NetworkUpgrade::FeaturenetUpgrade4,
            lock_time: zebra_chain::transaction::LockTime::Height(zebra_chain::block::Height(0)),
            expiry_height: zebra_chain::block::Height(214_000),
            inputs: vec![], outputs: vec![], sapling_shielded_data: None,
            orchard_shielded_data: None, ironwood_shielded_data: None,
            staking_action: Some(zcash_primitives::transaction::StakingAction::WithdrawDelegationBond {
                amount_zats: 3_000_000_007, unique_pubkey: BondKey([9; 32]), signature: BondSignature([0; 64]),
                spends: Some(zcash_primitives::transaction::TxId::from_bytes([10; 32])),
            }),
        };
        let bytes = tx.zcash_serialize_to_vec().unwrap();
        let parsed = TransactionParser::parse(&bytes, 213_000, "fixture", Network::Crosslink).unwrap();
        assert_eq!(parsed.version, 7);
        assert_eq!(parsed.staking_bond_key, Some(hex::encode([9; 32])));
        assert_eq!(parsed.staking_action_type.as_deref(), Some("WithdrawDelegationBond"));
        assert_eq!(parsed.staking_amount_zats, Some(3_000_000_007));
    }

    #[test]
    fn v14_reward_conversion_preserves_bond_target_and_exact_amount() {
        let action = zcash_primitives::transaction::StakingAction::ConvertFinalizerRewardToDelegationBond {
            unique_pubkey: BondKey([1; 32]), signature: BondSignature([0; 64]), bond_salt: BondSalt([2; 32]),
            this_finalizer: PubKeyID([3; 32]), amount_zats: 2_000_000_000_000_001,
            finalizer_signature: BondSignature([0; 64]),
        };
        let (kind, bond, target, amount) = TransactionParser::staking_action_fields(&action);
        assert_eq!(kind.as_deref(), Some("ConvertFinalizerRewardToDelegationBond"));
        assert_eq!(bond, Some(hex::encode([1; 32])));
        assert_eq!(target, Some(hex::encode([3; 32])));
        assert_eq!(amount, Some(2_000_000_000_000_001));
    }

    #[test]
    fn v14_unbonding_does_not_invent_a_target_or_amount() {
        let action = zcash_primitives::transaction::StakingAction::BeginDelegationUnbonding {
            unique_pubkey: BondKey([4; 32]), signature: BondSignature([0; 64]), spends: None,
        };
        let (kind, bond, target, amount) = TransactionParser::staking_action_fields(&action);
        assert_eq!(kind.as_deref(), Some("BeginDelegationUnbonding"));
        assert_eq!(bond, Some(hex::encode([4; 32])));
        assert_eq!(target, None);
        assert_eq!(amount, None);
    }

    #[test]
    fn test_address_encoding_mainnet() {
        let hash = hex::decode("0000000000000000000000000000000000000000").unwrap();
        let (p2pkh, p2sh) = TransactionParser::addr_prefixes(Network::Mainnet);
        assert!(TransactionParser::encode_address(&p2pkh, &hash).starts_with("t1"));
        assert!(TransactionParser::encode_address(&p2sh, &hash).starts_with("t3"));
    }

    #[test]
    fn test_address_encoding_testnet() {
        let hash = hex::decode("0000000000000000000000000000000000000000").unwrap();
        let (p2pkh, p2sh) = TransactionParser::addr_prefixes(Network::Testnet);
        assert!(TransactionParser::encode_address(&p2pkh, &hash).starts_with("tm"));
        assert!(TransactionParser::encode_address(&p2sh, &hash).starts_with("t2"));
    }
}
