use aeron_cache_embedded_client::{AeronCacheClient};
use mockito::Server;

#[test]
fn test_create_cache_success() {
    let mut server = Server::new();
    let mock = server.mock("PUT", "/api/v1/cache/test-cache")
        .with_status(201)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId": "test-cache", "operationStatus": "SUCCESS"}"#)
        .create();

    let client = AeronCacheClient::new(server.url(), "ws://localhost:7071".to_string());
    
    let result = client.create_cache("test-cache").unwrap();
    assert_eq!(result.cache_id, "test-cache");
    assert_eq!(result.operation_status, "SUCCESS");
    
    mock.assert();
}

#[test]
fn test_get_item_success() {
    let mut server = Server::new();
    let mock = server.mock("GET", "/api/v1/cache/test-cache/my-key")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId": "test-cache", "key": "my-key", "value": "my-value", "operationStatus": "SUCCESS"}"#)
        .create();

    let client = AeronCacheClient::new(server.url(), "ws://localhost:7071".to_string());
    
    let result = client.get_item("test-cache", "my-key").unwrap();
    assert_eq!(result.value, "my-value");
    
    mock.assert();
}

#[test]
fn test_server_error_throws() {
    let mut server = Server::new();
    let mock = server.mock("GET", "/api/v1/cache/test-cache/my-key")
        .with_status(500)
        .with_body("Internal Server Error")
        .create();

    let client = AeronCacheClient::new(server.url(), "ws://localhost:7071".to_string());
    
    let result = client.get_item("test-cache", "my-key");
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("500"));
    
    mock.assert();
}

#[test]
fn test_business_error_404_allowed() {
    let mut server = Server::new();
    let mock = server.mock("GET", "/api/v1/cache/test-cache/non-existent-key")
        .with_status(404)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId": "test-cache", "key": "non-existent-key", "value": "", "operationStatus": "UNKNOWN_KEY"}"#)
        .create();

    let client = AeronCacheClient::new(server.url(), "ws://localhost:7071".to_string());
    
    let result = client.get_item("test-cache", "non-existent-key").unwrap();
    assert_eq!(result.operation_status, "UNKNOWN_KEY");
    
    mock.assert();
}

#[test]
fn test_get_cache_items() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("GET", "/api/v1/cache/test-cache-get")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId":"test-cache-get","operationStatus":"SUCCESS","items":[{"key":"k1","value":"v1"}],"hash":3735928559}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let response = client.get_cache_items("test-cache-get").unwrap();

    assert_eq!(response.cache_id, "test-cache-get");
    assert_eq!(response.items.len(), 1);
    assert_eq!(response.items[0].key, "k1");
    assert_eq!(response.hash, 3735928559);
}

#[test]
fn test_get_cache_hash() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("GET", "/api/v1/cache/hash/test-cache-hash")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId":"test-cache-hash","operationStatus":"SUCCESS","hash":3735928559}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let response = client.get_cache_hash("test-cache-hash").unwrap();

    assert_eq!(response.cache_id, "test-cache-hash");
    assert_eq!(response.operation_status, "SUCCESS");
    assert_eq!(response.hash, 3735928559);
}

#[test]
fn test_get_counter_cache_hash() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("GET", "/api/v1/counters/hash/test-counter-hash")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId":"test-counter-hash","operationStatus":"UNKNOWN_CACHE","hash":0}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let response = client.get_counter_cache_hash("test-counter-hash").unwrap();

    assert_eq!(response.cache_id, "test-counter-hash");
    assert_eq!(response.operation_status, "UNKNOWN_CACHE");
    assert_eq!(response.hash, 0);
}

#[test]
fn test_clear_cache() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("PATCH", "/api/v1/cache/test-cache-clear")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId":"test-cache-clear","operationStatus":"SUCCESS"}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let response = client.clear_cache("test-cache-clear").unwrap();

    assert_eq!(response.operation_status, "SUCCESS");
}

#[test]
fn test_bulk_ops() {
    use aeron_cache_embedded_client::{BulkCacheOpsRequest, CacheOperationRequest, BulkOperationType};

    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("POST", "/api/v1/cache/bulkops")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"requestId": "req-1", "operationResponses": [{"requestId": "op-1", "status": "SUCCESS", "cacheId": "test-cache", "key": "k1"}]}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    
    let request = BulkCacheOpsRequest {
        request_id: "req-1".to_string(),
        operations: vec![
            CacheOperationRequest {
                operation_type: BulkOperationType::AddItem,
                request_id: "op-1".to_string(),
                cache_id: "test-cache".to_string(),
                key: Some("k1".to_string()),
                value: Some("v1".to_string()),
                ttl: None,
                counter_value: None,
            }
        ],
    };

    let response = client.bulk_ops(&request).unwrap();
    assert_eq!(response.request_id, "req-1");
    assert_eq!(response.operation_responses.len(), 1);
    assert_eq!(response.operation_responses[0].status, "SUCCESS");
}

#[test]
fn test_patch_item() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("PATCH", "/api/v1/cache/test-cache/my-key")
        .match_body(mockito::Matcher::PartialJsonString(r#"{"value":"{\"field\":\"newValue\"}"}"#.to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId": "test-cache", "key": "my-key", "operationStatus": "SUCCESS"}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let response = client.patch_item("test-cache", "my-key", r#"{"field":"newValue"}"#).unwrap();

    assert_eq!(response.cache_id, "test-cache");
    assert_eq!(response.key, "my-key");
    assert_eq!(response.operation_status, "SUCCESS");
    _m.assert();
}

#[test]
fn test_cancel_item_removal() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("POST", "/api/v1/cache/test-cache/my-key/cancel-removal")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId": "test-cache", "key": "my-key", "operationStatus": "SUCCESS"}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let response = client.cancel_item_removal("test-cache", "my-key").unwrap();

    assert_eq!(response.cache_id, "test-cache");
    assert_eq!(response.key, "my-key");
    assert_eq!(response.operation_status, "SUCCESS");
    _m.assert();
}

#[test]
fn test_get_caches() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("GET", "/api/v1/caches")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"[{"cacheId": "c1", "itemCount": 3}, {"cacheId": "c2", "itemCount": 0}]"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let caches = client.get_caches().unwrap();

    assert_eq!(caches.len(), 2);
    assert_eq!(caches[0].cache_id, "c1");
    assert_eq!(caches[0].item_count, 3);
    assert_eq!(caches[1].cache_id, "c2");
    _m.assert();
}

#[test]
fn test_get_stats() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("GET", "/api/v1/stats")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"totalOpsCount": 10, "totalCachesCount": 2, "totalItemsCount": 5, "errorCount": 1}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let stats = client.get_stats().unwrap();

    assert_eq!(stats.total_ops_count, 10);
    assert_eq!(stats.total_caches_count, 2);
    assert_eq!(stats.total_items_count, 5);
    assert_eq!(stats.error_count, 1);
    _m.assert();
}

#[test]
fn test_put_timed_item() {
    let mut server = mockito::Server::new();
    let url = server.url();

    let _m = server.mock("POST", "/api/v1/cache/timed/test-cache")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId": "test-cache", "key": "k1", "operationStatus": "SUCCESS"}"#)
        .create();

    let client = AeronCacheClient::new(url, "ws://localhost".into());
    let response = client.put_timed_item("test-cache", "k1", "v1", 1000).unwrap();

    assert_eq!(response.operation_status, "SUCCESS");
}

#[test]
fn test_trailing_slash_base_url_is_normalised() {
    let mut server = Server::new();
    let mock = server.mock("PUT", "/api/v1/cache/test-cache")
        .with_status(201)
        .with_header("content-type", "application/json")
        .with_body(r#"{"cacheId": "test-cache", "operationStatus": "SUCCESS"}"#)
        .create();

    // A base URL supplied with a trailing slash must not yield "//api/v1/...".
    let client = AeronCacheClient::new(format!("{}/", server.url()), "ws://localhost:7071".to_string());
    let result = client.create_cache("test-cache").unwrap();
    assert_eq!(result.cache_id, "test-cache");

    mock.assert();
}
