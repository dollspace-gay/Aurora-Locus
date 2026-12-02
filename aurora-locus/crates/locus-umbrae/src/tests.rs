use locus_repo::records::{parse_json, prepare_record};
use proptest::prelude::*;
use serde_json::{Value, json};

use super::*;

/// What Locus stores for a record: proto-blue's bytes and CID.
fn prepared(record: &Value) -> locus_repo::records::PreparedRecord {
    let collection = record["$type"].as_str().expect("$type");
    let value = parse_json(record).expect("record parses");
    prepare_record(collection, "3jzfcijpj2z2a", value, Some(false), 1 << 20).expect("prepares")
}

/// Umbrae must read every record Locus stores as canonical DRISL, give it
/// the same CID, and write the same bytes back.
fn assert_agrees(record: &Value) {
    let p = prepared(record);
    let value = record_value(&p.bytes).expect("Umbrae decodes proto-blue's bytes");
    assert_eq!(
        umbrae_core::drisl::encode(&value).expect("re-encodes"),
        p.bytes,
        "same bytes"
    );
    let theirs = umbrae_core::drisl::record_cid(&p.bytes).expect("CID");
    assert_eq!(theirs, cid(&p.cid).expect("bridges"), "same CID");
    assert_eq!(theirs.to_string(), p.cid.to_string_base32());
}

#[test]
fn umbrae_and_proto_blue_agree_on_records() {
    let blob = json!({"$type": "blob", "ref": {"$link": "bafkreibme22gw2h7y2h7tg2fhqotaqjucnbc24deqo72b6mkl2egezxhvy"}, "mimeType": "image/png", "size": 1234});
    for record in [
        json!({"$type": "app.bsky.feed.post", "text": "hello", "createdAt": "2026-12-02T00:00:00.000Z"}),
        json!({"$type": "app.bsky.feed.post", "text": "émoji 🌒 and ünïcode", "createdAt": "2026-12-02T00:00:00.000Z",
            "langs": ["en", "de"],
            "facets": [{"index": {"byteStart": 0, "byteEnd": 5}, "features": [{"$type": "app.bsky.richtext.facet#tag", "tag": "x"}]}],
            "embed": {"$type": "app.bsky.embed.images", "images": [{"alt": "", "image": blob}]}}),
        json!({"$type": "com.atproto.label.record", "uri": "at:space/did:plc:aaaa/tools.umbrae.space/c-x/did:plc:bbbb/app.bsky.feed.post/3jzfcijpj2z2a",
            "val": "!takedown", "cts": "2026-12-02T00:00:00.000Z"}),
        json!({"$type": "tools.umbrae.private.rules", "a": null, "bb": true, "c": -9007199254740991i64, "dddd": {"$bytes": "AAEC"},
            "e": [], "f": {}, "ab": {"z": 1, "y": [1, 2, {"x": "y"}]}}),
    ] {
        assert_agrees(&record);
    }
}

#[test]
fn an_empty_space_repo_has_the_spec_digest() {
    let digest = umbrae_core::LtHash::new().digest();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "e5a00aa9991ac8a5ee3109844d84a55583bd20572ad3ffcd42792f3c36b183ad"
    );
}

#[test]
fn the_set_hash_element_names_the_record() {
    let p = prepared(
        &json!({"$type": "app.bsky.feed.like", "subject": {"uri": "at://did:plc:a/app.bsky.feed.post/3jzfcijpj2z2a", "cid": "bafyreie5737gdxlw5i64vzichcalba3z2v5n6icifvx5xytvske7mr3hpm"}, "createdAt": "2026-12-02T00:00:00.000Z"}),
    );
    let element = set_hash_element("app.bsky.feed.like", "3jzfcijpj2z2a", &p.cid);
    assert_eq!(
        element,
        format!(
            "app.bsky.feed.like/3jzfcijpj2z2a/{}",
            p.cid.to_string_base32()
        )
    );
}

/// JSON values atproto data allows (no floats), with keys that sort
/// differently by length-first and bytewise order.
fn data() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-(1i64 << 53) + 1..(1i64 << 53)).prop_map(|n| json!(n)),
        ".{0,12}".prop_map(Value::String),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
            prop::collection::btree_map("k[a-z0-9é🌒]{0,6}", inner, 0..6)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]
    #[test]
    fn any_record_hashes_the_same_both_ways(
        fields in prop::collection::btree_map("k[a-zé]{0,5}", data(), 0..6)
    ) {
        let mut record = serde_json::Map::new();
        record.insert("$type".into(), json!("tools.umbrae.private.rules"));
        record.extend(fields);
        assert_agrees(&Value::Object(record));
    }
}
