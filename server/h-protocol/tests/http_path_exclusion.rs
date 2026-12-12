//! Exclusion runs after real HTTP framing/pairing and before either downstream sink.

use std::sync::Arc;

use bytes::Bytes;
use h_capture::{ConnTuple, FlowSynthesizer, StreamDir, SynthConfig};
use h_common::internal_metrics::{Metric, MetricsSvc, MetricsSystem};
use h_protocol::joiner::PENDING_STALE_TIMEOUT_US;
use h_protocol::model::{HttpParseEvent, HttpRequestData, HttpResponseData};
use h_protocol::net::FlowKey;
use h_protocol::{spawn_http_joiner_stage_with_excluded_paths, HttpExchange, HttpJoinerEvent};
use tokio::sync::mpsc;

async fn dispatch(
    events: Vec<HttpParseEvent>,
    prefixes: Vec<String>,
) -> (Vec<HttpJoinerEvent>, Vec<HttpExchange>, Arc<MetricsSvc>) {
    let (input_tx, input_rx) = mpsc::channel(128);
    let (llm_tx, mut llm_rx) = mpsc::channel(128);
    let (storage_tx, mut storage_rx) = mpsc::channel(128);
    let mut metrics = MetricsSystem::new();
    let handles = spawn_http_joiner_stage_with_excluded_paths(
        vec![input_rx],
        vec![llm_tx],
        Some(storage_tx),
        prefixes,
        &mut metrics,
    );
    let svc = metrics.start();
    for event in events {
        input_tx.send(event).await.unwrap();
    }
    drop(input_tx);
    for handle in handles {
        handle.await.unwrap();
    }
    let mut llm = Vec::new();
    while let Some(event) = llm_rx.recv().await {
        llm.push(event);
    }
    let mut storage = Vec::new();
    while let Some(exchange) = storage_rx.recv().await {
        storage.push(exchange);
    }
    (llm, storage, svc)
}

fn request(path: &str, port: u16) -> HttpRequestData {
    let client = ("198.51.100.4".parse().unwrap(), port);
    let server = ("192.0.2.10".parse().unwrap(), 8080);
    HttpRequestData {
        flow_key: FlowKey::new("test-source".into(), client.0, client.1, server.0, server.1),
        client_addr: client,
        server_addr: server,
        method: "POST".into(),
        uri: path.into(),
        version: 1,
        headers: vec![],
        body: Bytes::from_static(b"request-body"),
        timestamp_us: 1_000,
        process: None,
    }
}

fn response(request: &HttpRequestData) -> HttpResponseData {
    HttpResponseData {
        flow_key: request.flow_key.clone(),
        client_addr: request.client_addr,
        server_addr: request.server_addr,
        status: 200,
        version: 1,
        headers: vec![],
        body: Bytes::from_static(b"response-body"),
        first_byte_timestamp_us: 2_000,
        complete_timestamp_us: 3_000,
        process: None,
    }
}

#[tokio::test]
async fn path_prefix_rules_gate_both_sinks_without_matching_query_or_neighbor_paths() {
    let cases = [
        ("/v1/images/generations", true),
        ("/v1/images/edits?size=large", true),
        ("https://api.example.test/v1/images/generations?x=1", true),
        ("http://api.example.test:8080/v1/images/edits", true),
        ("/v1/images-other/generations", false),
        ("/v1/images", false),
        (
            "/v1/chat/completions?redirect=/v1/images/generations",
            false,
        ),
        (
            "https://api.example.test?redirect=/v1/images/generations",
            false,
        ),
        ("/V1/images/generations", false),
        ("/v1/images%2Fgenerations", false),
    ];
    for (path, excluded) in cases {
        let req = request(path, 51000);
        let resp = response(&req);
        let (llm, storage, svc) = dispatch(
            vec![
                HttpParseEvent::HttpRequest(req),
                HttpParseEvent::HttpResponse(resp),
            ],
            vec!["/v1/images/".into()],
        )
        .await;
        assert_eq!(storage.len(), usize::from(!excluded), "storage: {path}");
        assert_eq!(llm.len(), if excluded { 0 } else { 2 }, "LLM: {path}");
        let values = svc.snapshot().values;
        assert_eq!(values[&Metric::HttpRequestsExcluded], u64::from(excluded));
        assert_eq!(values[&Metric::HttpExchangesExcluded], u64::from(excluded));
    }
}

#[tokio::test]
async fn default_empty_exclusions_preserve_image_requests_and_full_bodies() {
    let req = request("/v1/images/generations", 51000);
    let resp = response(&req);
    let (llm, storage, _) = dispatch(
        vec![
            HttpParseEvent::HttpRequest(req),
            HttpParseEvent::HttpResponse(resp),
        ],
        vec![],
    )
    .await;
    assert_eq!(llm.len(), 2);
    assert_eq!(storage.len(), 1);
    assert_eq!(storage[0].request.body.as_ref(), b"request-body");
    assert_eq!(storage[0].response.body.as_ref(), b"response-body");
}

#[tokio::test]
async fn excluded_partial_and_unpaired_responses_still_allow_timeout_heartbeats() {
    let excluded = request("/v1/images/edits?partial=1", 51000);
    let missing_response = request("/v1/images/generations", 51001);
    let orphan = response(&request("/v1/images/edits", 51002));
    let mut partial = response(&excluded);
    partial.status = 0; // FlowWorker emits a partial response when a flow expires.
    partial.body = Bytes::from_static(b"partial-image-payload");
    let heartbeat_ts = 1_001 + PENDING_STALE_TIMEOUT_US;
    let (llm, storage, svc) = dispatch(
        vec![
            HttpParseEvent::HttpRequest(excluded),
            HttpParseEvent::HttpResponse(partial),
            HttpParseEvent::HttpRequest(missing_response),
            HttpParseEvent::HttpResponse(orphan),
            HttpParseEvent::Heartbeat {
                ts: heartbeat_ts,
                source_id: "test-source".into(),
            },
        ],
        vec!["/v1/images/".into()],
    )
    .await;
    assert!(storage.is_empty());
    assert!(
        matches!(llm.as_slice(), [HttpJoinerEvent::Heartbeat { ts, source_id }] if *ts == heartbeat_ts && source_id == "test-source")
    );
    let values = svc.snapshot().values;
    assert_eq!(values[&Metric::HttpJoinerExpired], 1);
    assert_eq!(values[&Metric::HttpJoinerUnpaired], 1);
    assert_eq!(values[&Metric::HttpJoinerPending], 0);
    assert_eq!(values[&Metric::HttpRequestsExcluded], 2);
    assert_eq!(values[&Metric::HttpExchangesExcluded], 1);
}

fn http_request(path: &str, body: &[u8]) -> Vec<u8> {
    let mut wire = format!("POST {path} HTTP/1.1\r\nHost: api.example.test\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    wire.extend_from_slice(body);
    wire
}

fn http_response(body: &[u8]) -> Vec<u8> {
    let mut wire = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    wire.extend_from_slice(body);
    wire
}

#[tokio::test]
async fn image_then_text_keepalive_preserves_sources_and_byte_exact_text_in_both_sinks() {
    const TEXT_REQUEST: &[u8] = br#"{"model":"text-model","messages":[{"role":"user","content":"Explain /v1/images/generations and image generation; preserve this text."}]}"#;
    const TEXT_RESPONSE: &[u8] = br#"{"choices":[{"message":{"content":"Image endpoints accept image prompts. This response is text."}}]}"#;
    let mut events = Vec::new();
    for source in ["source-a", "source-b"] {
        let mut synth = FlowSynthesizer::new(SynthConfig {
            source_id: source.into(),
            segment_size: 64,
            ..Default::default()
        });
        let tuple = ConnTuple {
            client: "198.51.100.4:51000".parse().unwrap(),
            server: "192.0.2.10:8080".parse().unwrap(),
        };
        let mut frames = synth.open(1, tuple, 1_000);
        let mut client_offset = 0;
        let mut server_offset = 0;
        for (path, req_body, resp_body, ts) in [
            (
                "/v1/images/generations?size=large",
                br#"{"prompt":"image-prompt"}"#.as_slice(),
                br#"{"data":[{"b64_json":"image-payload"}]}"#.as_slice(),
                2_000,
            ),
            ("/v1/chat/completions", TEXT_REQUEST, TEXT_RESPONSE, 4_000),
        ] {
            let request_wire = http_request(path, req_body);
            let response_wire = http_response(resp_body);
            frames.extend(synth.data(
                1,
                StreamDir::ClientToServer,
                &request_wire,
                client_offset,
                ts,
            ));
            frames.extend(synth.data(
                1,
                StreamDir::ServerToClient,
                &response_wire,
                server_offset,
                ts + 1_000,
            ));
            client_offset += request_wire.len() as u64;
            server_offset += response_wire.len() as u64;
        }
        frames.extend(synth.close(1, 6_000));
        let mut metrics = MetricsSystem::new();
        let worker_metrics = metrics.register_worker("parser-test", Metric::ALL);
        let _svc = metrics.start();
        let mut worker = h_protocol::tcp::FlowWorker::new(worker_metrics);
        for packet in frames {
            let parsed = h_protocol::de::decode(
                &packet.data,
                packet.link_type,
                packet.timestamp_us,
                packet.source_id,
            )
            .unwrap();
            events.extend(worker.process(h_protocol::WorkerInput::Packet(parsed)));
        }
        events.push(HttpParseEvent::Heartbeat {
            ts: 7_000,
            source_id: source.into(),
        });
    }
    // The image payload is framed and paired locally before exclusion.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, HttpParseEvent::HttpRequest(_)))
            .count(),
        4
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, HttpParseEvent::HttpResponse(_)))
            .count(),
        4
    );
    let (llm, storage, svc) = dispatch(events, vec!["/v1/images/".into()]).await;
    assert_eq!(storage.len(), 2);
    assert_eq!(llm.len(), 6);
    let values = svc.snapshot().values;
    assert_eq!(values[&Metric::HttpRequestsExcluded], 2);
    assert_eq!(values[&Metric::HttpExchangesExcluded], 2);
    for (i, source) in ["source-a", "source-b"].into_iter().enumerate() {
        let exchange = &storage[i];
        assert_eq!(exchange.source_id(), source);
        assert_eq!(exchange.request.uri, "/v1/chat/completions");
        assert_eq!(exchange.request.body.as_ref(), TEXT_REQUEST);
        assert_eq!(exchange.response.body.as_ref(), TEXT_RESPONSE);
        assert!(
            matches!(&llm[i * 3], HttpJoinerEvent::Request(req) if req.flow_key.source_id == source && req.body.as_ref() == TEXT_REQUEST)
        );
        assert!(
            matches!(&llm[i * 3 + 1], HttpJoinerEvent::Exchange { id, request, response, .. } if id == &exchange.id && request.body.as_ref() == TEXT_REQUEST && response.body.as_ref() == TEXT_RESPONSE)
        );
        assert!(
            matches!(&llm[i * 3 + 2], HttpJoinerEvent::Heartbeat { source_id, .. } if source_id == source)
        );
    }
}
