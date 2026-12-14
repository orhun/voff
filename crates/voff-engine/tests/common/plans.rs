//! Plans shared by the contract tests.
#![allow(dead_code)]

/// Version 1 of the values API: the response field is `value`.
pub const API_CONTRACT: &str = r#"{"openapi":"3.1.0","info":{"title":"values","version":"1"},"paths":{"/value":{"get":{"responses":{"200":{"description":"{\"value\": 1}"}}}}}}"#;

/// The phase one plan, with contracts and items that refer to api.json.
pub fn contract_plan(contracts: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "shared_contract":"api/value.txt and ui/value.txt both contain value=1.",
        "contracts": contracts,
        "proposals":[
            {"target_agent":"Api","objective":"api","owned_paths":["api"],"acceptance_criteria":["api value written"],"contract_refs":["api.json"]},
            {"target_agent":"Ui","objective":"ui","owned_paths":["ui"],"acceptance_criteria":["ui value written"],"contract_refs":["api.json"]}
        ],
        "integration":{"target_agent":"Integrator","objective":"integrate","acceptance_criteria":["values match"]}
    })
}

/// Version 2 of the values API: the response field is `amount`.
pub const API_CONTRACT_V2: &str = r#"{"openapi":"3.1.0","info":{"title":"values","version":"2"},"paths":{"/value":{"get":{"responses":{"200":{"description":"{\"amount\": 1}"}}}}}}"#;

/// The plan's only contract: api.json, version 1.
pub fn api_contract() -> serde_json::Value {
    serde_json::json!([{"name":"api.json","kind":"openapi","content":API_CONTRACT}])
}

/// A blocking proposal to change api.json to version 2.
pub fn propose_amount() -> serde_json::Value {
    serde_json::json!({
        "kind": "interface_change_proposal",
        "body": "The response field must be amount, not value.",
        "contract": "api.json",
        "content": API_CONTRACT_V2,
        "blocking": true
    })
}

/// A decision on proposal `id`.
pub fn decide(id: &str, accepted: bool, reason: &str) -> serde_json::Value {
    serde_json::json!({"kind": "decision", "body": reason, "reply_to": id, "accepted": accepted})
}
