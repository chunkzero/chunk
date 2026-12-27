use super::*;

#[test]
fn unsupported_fields_and_unbounded_strings_fail_generation() {
    let mut data: Value =
        serde_json::from_str(include_str!("../../../chunk-protocol/data/26.4.1/protocol.json")).unwrap();
    data["handshaking"]["toServer"]["types"]["packet_set_protocol"][1][0]["type"] = "unknown".into();
    assert!(generate_packet(&data, &PACKETS[0]).unwrap_err().to_string().contains("unsupported wire type"));
    data["handshaking"]["toServer"]["types"]["packet_set_protocol"][1][0]["type"] = "string".into();
    assert!(generate(&data).unwrap_err().to_string().contains("protocolVersion: missing limit"));
}

#[test]
fn unsupported_nested_shapes_report_packet_and_field() {
    use serde_json::json;

    let original: Value =
        serde_json::from_str(include_str!("../../../chunk-protocol/data/26.4.1/protocol.json")).unwrap();
    for schema in [
        json!(["buffer", {"countType": "i32"}]),
        json!(["buffer", {"countType": "varint", "count": 8}]),
        json!(["switch", {"compareTo": "other", "fields": {}}]),
        json!(["option", "unknown"]),
        json!(["array", {"countType": "varint", "type": ["container", [{"name": "bytes", "type": "restBuffer"}]]}]),
    ] {
        let mut data = original.clone();
        data["login"]["toClient"]["types"]["packet_encryption_begin"][1][2]["type"] = schema;
        let error = generate(&data).unwrap_err().to_string();
        assert!(error.contains("login.toClient.encryption_begin: publicKey:"), "{error}");
    }
    let mut data = original;
    data["login"]["toClient"]["types"]["packet_encryption_begin"][1][2]["type"] = json!("restBuffer");
    assert!(generate(&data).unwrap_err().to_string().contains("restBuffer must be the last field"));
}
