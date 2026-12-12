use fluxd_consensus::money::COIN;
use fluxd_fluxnode::cache::{
    apply_fluxnode_tx, load_fluxnode_delegates, lookup_operator_pubkey, FluxnodeStartMeta,
};
use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus};
use fluxd_fluxnode::validation::validate_fluxnode_tx;
use fluxd_primitives::encoding::{encode, Encodable, Encoder};
use fluxd_primitives::hash::hex_decode;
use fluxd_primitives::{OutPoint, Transaction};
use fluxd_storage::{memory::MemoryStore, Column, KeyValueStore, WriteBatch};

#[test]
fn v6_start_confirm_and_update_preserve_delegates_and_payment_history() {
    let store = MemoryStore::new();
    let collateral = OutPoint {
        hash: [0x12; 32],
        index: 7,
    };
    let key = encode(&collateral);

    // Use the unsigned SER_GETHASH layout. The cache receives already checked payloads.
    let apply = |body: Encoder, height, meta| {
        let bytes = body.into_inner();
        let tx = Transaction::consensus_decode_for_hash(&bytes).unwrap();
        assert_eq!(tx.consensus_encode_for_hash().unwrap(), bytes);
        validate_fluxnode_tx(tx.fluxnode.as_ref().unwrap(), tx.version).unwrap();
        let mut batch = WriteBatch::new();
        let record = apply_fluxnode_tx(&store, &mut batch, &tx, height, meta)
            .unwrap()
            .unwrap();
        store.write_batch(&batch).unwrap();
        let raw = store.get(Column::Fluxnode, &key).unwrap().unwrap();
        assert_eq!(FluxnodeRecord::decode(&raw).unwrap(), record);
        record
    };

    let owner =
        hex_decode("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798").unwrap();
    let operator =
        hex_decode("02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5").unwrap();
    let delegates = [
        hex_decode("02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9").unwrap(),
        hex_decode("02e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd13").unwrap(),
    ];
    let mut start = Encoder::new();
    start.write_i32_le(6);
    start.write_u8(2); // START
    start.write_i32_le(0x0101); // Normal collateral with delegates
    collateral.consensus_encode(&mut start);
    start.write_var_bytes(&owner);
    start.write_var_bytes(&operator);
    start.write_u32_le(1_770_000_000);
    start.write_bytes(&[1, 1, 1, 2]); // Enabled, version 1, UPDATE, two keys
    for delegate in &delegates {
        start.write_var_bytes(delegate);
    }
    let meta = FluxnodeStartMeta {
        tier: 1,
        collateral_value: 1_000 * COIN,
    };
    let mut expected = apply(start, 2_030_000, Some(meta));
    assert_eq!(expected.collateral, collateral);
    assert_eq!(expected.status, FluxnodeStatus::Started);
    assert_eq!(expected.start_height, 2_030_000);
    assert_eq!(expected.confirmed_height, 0);
    assert_eq!(expected.last_confirmed_height, 0);
    assert_eq!(expected.tier, meta.tier);
    assert_eq!(expected.last_paid_height, 0);
    assert_eq!(expected.collateral_value, meta.collateral_value);
    assert!(expected.delegates.is_some());

    let confirm = |kind, timestamp, ip: &str| {
        let mut body = Encoder::new();
        body.write_i32_le(6);
        body.write_u8(4); // CONFIRM
        collateral.consensus_encode(&mut body);
        body.write_u32_le(timestamp);
        body.write_u8(meta.tier);
        body.write_u32_le(timestamp + 1);
        body.write_u8(kind);
        body.write_var_str(ip);
        body
    };
    expected.status = FluxnodeStatus::Confirmed;
    expected.confirmed_height = 2_030_005;
    expected.last_confirmed_height = 2_030_005;
    expected.ip = "192.0.2.1".into();
    assert_eq!(
        apply(confirm(0, 1_770_000_150, &expected.ip), 2_030_005, None),
        expected
    );

    // Simulate a payout between confirmations, then change the service address.
    expected.last_paid_height = 2_030_050;
    let mut payment = WriteBatch::new();
    payment.put(Column::Fluxnode, key.as_slice(), expected.encode());
    store.write_batch(&payment).unwrap();
    expected.last_confirmed_height = 2_030_506;
    expected.ip = "192.0.2.2".into();
    assert_eq!(
        apply(confirm(1, 1_770_015_180, &expected.ip), 2_030_506, None),
        expected
    );
    assert_eq!(
        lookup_operator_pubkey(&store, &collateral).unwrap(),
        Some(operator)
    );
    let saved = load_fluxnode_delegates(&store, &collateral)
        .unwrap()
        .unwrap();
    assert_eq!(saved.delegate_starting_keys, delegates);
}
