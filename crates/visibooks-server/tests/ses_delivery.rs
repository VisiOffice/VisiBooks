//! End-to-end integration tests for live AWS SES v2 delivery, crash-safe
//! outbox claiming and retries, verified AWS SNS webhooks (`POST /webhooks/ses`),
//! delivery/open/click/bounce/complaint tracking, and bounce/complaint
//! suppression (issue #72, SEAM(#72-ses)).
//!
//! All external I/O uses a local fake SES v2 HTTP server and [`FakeSnsHttpClient`];
//! zero external network calls, invented `example.test` addresses only.

mod common;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

static OUTBOX_WORKER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, Duration, Utc};
use common::{TestApp, code, empty};
use der::asn1::{BitString, Int, ObjectIdentifier, UtcTime};
use der::{Encode, Tag, TagMode, TagNumber};
use http_body_util::BodyExt;
use rand::rngs::OsRng;
use rsa::pkcs1v15::{Pkcs1v15Sign, SigningKey};
use rsa::pkcs8::EncodePublicKey;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt;
use uuid::Uuid;
use visibooks_domain::mail::{
    DEFAULT_SES_CONFIGURATION_SET, DeliveryStatus, HEADER_INVOICE_ID, HEADER_SES_CONFIGURATION_SET, OutboxStatus,
    SuppressionReason,
};
use visibooks_domain::ses_sns::SnsEnvelope;
use visibooks_server::mailer::{MailConfig, MailError, RecordingMailer, SesConfig, SesMailer};
use visibooks_server::outbox::{DeliveryActor, OutboxDeliveryOutcome, deliver_outbox_row, process_due_outbox};
use visibooks_server::ses_webhook::{FakeSnsHttpClient, SES_WEBHOOK_PATH};
use visibooks_store::mail as mail_store;

// ── Test X.509 certificate & SNS signing helpers ──────────────────────────────

struct TestSnsSigner {
    private_key: RsaPrivateKey,
    cert_pem: String,
    cert_url: String,
}

impl TestSnsSigner {
    fn generate(cert_url: &str, not_before: DateTime<Utc>, not_after: DateTime<Utc>) -> Self {
        let mut rng = OsRng;
        let private_key = RsaPrivateKey::new(&mut rng, 2048).expect("generate 2048-bit RSA key");
        let public_key = RsaPublicKey::from(&private_key);
        let cert_pem = build_self_signed_x509_pem(&public_key, not_before, not_after);
        Self {
            private_key,
            cert_pem,
            cert_url: cert_url.to_owned(),
        }
    }

    fn sign_envelope(&self, mut env: SnsEnvelope) -> SnsEnvelope {
        env.signing_cert_url = self.cert_url.clone();
        let canonical = env.canonical_string_to_sign().expect("canonical string");
        let sig_bytes = match env.signature_version.as_str() {
            "2" => {
                let signing_key = SigningKey::<Sha256>::new(self.private_key.clone());
                signing_key.sign(canonical.as_bytes()).to_bytes().to_vec()
            }
            "1" => {
                // RFC 3447 DigestInfo prefix for SHA-1 + 20-byte SHA-1 digest.
                const SHA1_DIGEST_INFO_PREFIX: [u8; 15] = [
                    0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04, 0x14,
                ];
                let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, canonical.as_bytes());
                let mut digest_info = Vec::with_capacity(SHA1_DIGEST_INFO_PREFIX.len() + digest.as_ref().len());
                digest_info.extend_from_slice(&SHA1_DIGEST_INFO_PREFIX);
                digest_info.extend_from_slice(digest.as_ref());
                self.private_key
                    .sign(Pkcs1v15Sign::new_unprefixed(), &digest_info)
                    .expect("sign sha1 pkcs1v15")
            }
            other => panic!("unsupported test SignatureVersion {other}"),
        };
        env.signature = BASE64_STANDARD.encode(&sig_bytes);
        env
    }
}

/// Builds a minimal valid DER-encoded X.509 v3 PEM certificate containing the
/// given RSA SubjectPublicKeyInfo and validity timestamps.
fn build_self_signed_x509_pem(
    public_key: &RsaPublicKey,
    not_before: DateTime<Utc>,
    not_after: DateTime<Utc>,
) -> String {
    let spki_der = public_key.to_public_key_der().expect("encode SPKI DER");

    let version_der = der_explicit_context(0, &Int::new(&[2]).unwrap().to_der().unwrap());
    let serial_der = Int::new(&[1]).unwrap().to_der().unwrap();
    let sha256_rsa_oid = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
    let alg_id_der = der_sequence(&[sha256_rsa_oid.to_der().unwrap(), vec![0x05, 0x00]]);
    let empty_name_der = der_sequence(&[]);

    let nb = UtcTime::from_unix_duration(StdDuration::from_secs(not_before.timestamp() as u64)).unwrap();
    let na = UtcTime::from_unix_duration(StdDuration::from_secs(not_after.timestamp() as u64)).unwrap();
    let validity_der = der_sequence(&[nb.to_der().unwrap(), na.to_der().unwrap()]);

    let tbs_der = der_sequence(&[
        version_der,
        serial_der,
        alg_id_der.clone(),
        empty_name_der.clone(),
        validity_der,
        empty_name_der,
        spki_der.as_bytes().to_vec(),
    ]);

    let dummy_sig = BitString::from_bytes(&[0u8; 32]).unwrap().to_der().unwrap();
    let cert_der = der_sequence(&[tbs_der, alg_id_der, dummy_sig]);

    let b64 = BASE64_STANDARD.encode(&cert_der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

fn der_sequence(parts: &[Vec<u8>]) -> Vec<u8> {
    let content: Vec<u8> = parts.iter().flat_map(|p| p.iter().copied()).collect();
    der_tlv(0x30, &content)
}

fn der_explicit_context(tag_num: u8, inner: &[u8]) -> Vec<u8> {
    let _ = (
        Tag::ContextSpecific {
            number: TagNumber::new(tag_num),
            constructed: true,
        },
        TagMode::Explicit,
    );
    der_tlv(0xA0 | tag_num, inner)
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xFF) as u8);
    } else {
        panic!("test DER length too large: {len}");
    }
    out.extend_from_slice(content);
    out
}

// ── Fake local SES v2 HTTP server ─────────────────────────────────────────────

type CapturedSesRequest = (BTreeMap<String, String>, Value);

#[derive(Clone)]
struct FakeSesResponse {
    status: StatusCode,
    err_type: Option<&'static str>,
    retry_after: Option<&'static str>,
    body: Value,
}

#[derive(Clone)]
struct FakeSesHandlerState {
    responses: Arc<Mutex<VecDeque<FakeSesResponse>>>,
    captured: Arc<Mutex<Vec<CapturedSesRequest>>>,
    seq: Arc<Mutex<u64>>,
}

#[derive(Clone)]
struct FakeSesServer {
    responses: Arc<Mutex<VecDeque<FakeSesResponse>>>,
    captured: Arc<Mutex<Vec<CapturedSesRequest>>>,
    base_url: String,
    _task: Arc<tokio::task::JoinHandle<()>>,
}

impl FakeSesServer {
    async fn start() -> Self {
        let responses = Arc::new(Mutex::new(VecDeque::new()));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let seq = Arc::new(Mutex::new(0u64));

        let app = Router::new()
            .route("/v2/email/outbound-emails", post(fake_ses_send_email))
            .with_state(FakeSesHandlerState {
                responses: responses.clone(),
                captured: captured.clone(),
                seq,
            });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        Self {
            responses,
            captured,
            base_url: format!("http://{addr}"),
            _task: Arc::new(task),
        }
    }

    fn push_response(&self, resp: FakeSesResponse) {
        self.responses.lock().unwrap().push_back(resp);
    }

    fn captured(&self) -> Vec<CapturedSesRequest> {
        self.captured.lock().unwrap().clone()
    }

    fn call_count(&self) -> usize {
        self.captured.lock().unwrap().len()
    }
}

async fn fake_ses_send_email(
    State(st): State<FakeSesHandlerState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let hdrs: BTreeMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_owned(), s.to_owned())))
        .collect();
    st.captured.lock().unwrap().push((hdrs, body));

    if let Some(next) = st.responses.lock().unwrap().pop_front() {
        let mut resp = (next.status, Json(next.body)).into_response();
        if let Some(et) = next.err_type {
            resp.headers_mut().insert("x-amzn-errortype", et.parse().unwrap());
        }
        if let Some(ra) = next.retry_after {
            resp.headers_mut().insert("retry-after", ra.parse().unwrap());
        }
        return resp;
    }

    let mut n = st.seq.lock().unwrap();
    *n += 1;
    let msg_id = format!("01000195-fake-ses-{:04}", *n);
    (StatusCode::OK, Json(json!({ "MessageId": msg_id }))).into_response()
}

// ── Shared book/invoice test helpers ──────────────────────────────────────────

async fn setup_posting_accounts(app: &TestApp, owner: &visibooks_server::Actor, c: Uuid) -> Uuid {
    let ar = TestApp::ok(
        app.run(
            owner,
            c,
            "account.create",
            json!({ "name": "Accounts Receivable", "number": "1200", "account_type": "asset", "sub_type": "accounts_receivable" }),
        )
        .await,
    );
    let rev = TestApp::ok(
        app.run(
            owner,
            c,
            "account.create",
            json!({ "name": "Consulting Revenue", "number": "4000", "account_type": "revenue" }),
        )
        .await,
    );
    let ar_id = Uuid::parse_str(ar["account"]["id"].as_str().unwrap()).unwrap();
    let rev_id = Uuid::parse_str(rev["account"]["id"].as_str().unwrap()).unwrap();
    TestApp::ok(
        app.run(
            owner,
            c,
            "settings.update",
            json!({
                "ar_account_id": ar_id,
                "default_revenue_account_id": rev_id,
            }),
        )
        .await,
    );
    rev_id
}

async fn create_customer(
    app: &TestApp,
    owner: &visibooks_server::Actor,
    c: Uuid,
    name: &str,
    email: Option<&str>,
    extra: &[&str],
) -> Uuid {
    let mut body = json!({
        "name": name,
        "contact_type": "customer",
        "email_recipients": extra,
    });
    if let Some(e) = email {
        body["email"] = json!(e);
    }
    let created = TestApp::ok(app.run(owner, c, "contact.create", body).await);
    Uuid::parse_str(created["contact"]["id"].as_str().unwrap()).unwrap()
}

async fn create_and_post_invoice(
    app: &TestApp,
    owner: &visibooks_server::Actor,
    c: Uuid,
    contact_id: Uuid,
) -> (Uuid, Value) {
    let created = TestApp::ok(
        app.run(
            owner,
            c,
            "invoice.create",
            json!({
                "contact_id": contact_id,
                "issue_date": "2026-01-15",
                "due_date": "2026-02-14",
                "lines": [
                    { "description": "Advisory Retainer", "quantity": "2", "unit_price_cents": 15000 }
                ]
            }),
        )
        .await,
    );
    let id = Uuid::parse_str(created["invoice"]["id"].as_str().unwrap()).unwrap();
    let posted = TestApp::ok(app.confirm(owner, c, "invoice.post", json!({ "id": id })).await);
    (id, posted)
}

async fn post_ses_webhook(app: &TestApp, body: &[u8]) -> (StatusCode, Value) {
    let req = Request::post(SES_WEBHOOK_PATH)
        .header("content-type", "application/json")
        .body(Body::from(body.to_vec()))
        .unwrap();
    let resp = visibooks_server::router(app.state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json_val: Value =
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    (status, json_val)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ses_mailer_delivers_raw_mime_stores_provider_id_handles_retries_and_4xx_rejections() {
    let _worker_guard = OUTBOX_WORKER_TEST_LOCK.lock().await;
    let Some(mut app) = TestApp::new().await else { return };
    let fake_ses = FakeSesServer::start().await;

    let ses_mailer = SesMailer::new(
        MailConfig::default(),
        SesConfig {
            region: "us-east-1".into(),
            access_key_id: "AKIAFAKETEST".into(),
            secret_access_key: "fake-secret-never-logged".into(),
            session_token: None,
            endpoint: Some(fake_ses.base_url.clone()),
        },
    )
    .unwrap()
    .with_clock(app.state.clock.clone());
    app.state.mailer = Arc::new(ses_mailer);

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    TestApp::ok(
        app.run(&owner, c, "company.rename", json!({ "name": "Café Harbor LLC" }))
            .await,
    );
    setup_posting_accounts(&app, &owner, c).await;

    let customer = create_customer(
        &app,
        &owner,
        c,
        "Northwind Supply",
        Some("billing@northwind.example.test"),
        &[],
    )
    .await;
    let (inv_id, _) = create_and_post_invoice(&app, &owner, c, customer).await;

    // 1. Live SES success: stores SES MessageId, clears stored payload, sends valid SigV4 + raw MIME + PDF.
    let sent = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    assert_eq!(sent["sent"], true);
    assert_eq!(sent["provider_message_id"], "01000195-fake-ses-0001");
    assert_eq!(fake_ses.call_count(), 1);

    let (hdrs, body) = &fake_ses.captured()[0];
    assert!(
        hdrs["authorization"]
            .starts_with("AWS4-HMAC-SHA256 Credential=AKIAFAKETEST/20260115/us-east-1/ses/aws4_request,")
    );
    assert_eq!(body["ConfigurationSetName"], DEFAULT_SES_CONFIGURATION_SET);
    let raw_mime = String::from_utf8(
        BASE64_STANDARD
            .decode(body["Content"]["Raw"]["Data"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert!(raw_mime.contains(&format!("{HEADER_INVOICE_ID}: {inv_id}")));
    assert!(raw_mime.contains(&format!(
        "{HEADER_SES_CONFIGURATION_SET}: {DEFAULT_SES_CONFIGURATION_SET}"
    )));
    assert!(
        raw_mime.contains("=?UTF-8?B?"),
        "non-ASCII company name must use RFC 2047"
    );
    assert!(raw_mime.contains("application/pdf"));

    {
        let mut tx = app.store.begin(c).await.unwrap();
        let rows = mail_store::list_outbox_for_record(&mut tx, "invoice", inv_id)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, OutboxStatus::Sent);
        assert_eq!(rows[0].provider_message_id.as_deref(), Some("01000195-fake-ses-0001"));
        assert_eq!(rows[0].attempts, 1);
        assert!(rows[0].payload.is_none(), "payload cleared after terminal sent");
        tx.rollback().await.unwrap();
    }

    // 2. Throttling (429 with Retry-After: 90) -> row stays pending with backoff; 503 retries; 200 succeeds!
    app.set_now(app.now() + Duration::seconds(10));
    fake_ses.push_response(FakeSesResponse {
        status: StatusCode::TOO_MANY_REQUESTS,
        err_type: Some("TooManyRequestsException"),
        retry_after: Some("90"),
        body: json!({ "message": "Rate exceeded" }),
    });
    fake_ses.push_response(FakeSesResponse {
        status: StatusCode::SERVICE_UNAVAILABLE,
        err_type: Some("ServiceUnavailableException"),
        retry_after: None,
        body: json!({ "message": "SES temporarily unavailable" }),
    });

    let queued = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    assert_eq!(queued["sent"], false);
    assert_eq!(queued["queued"], true);
    assert_eq!(queued["status"], "pending");
    assert_eq!(queued["attempts"], 1);
    let queued_outbox_id = Uuid::parse_str(queued["outbox_id"].as_str().unwrap()).unwrap();

    // Before Retry-After (90s) elapses, process_due_outbox does NOT retry.
    let early = process_due_outbox(&app.state, app.now() + Duration::seconds(45), 50)
        .await
        .unwrap();
    assert_eq!(early.examined, 0);
    assert_eq!(fake_ses.call_count(), 2);

    // At +91s, attempt 2 hits 503 -> rescheduled with 60s exponential backoff (attempts = 2).
    let t_attempt2 = app.now() + Duration::seconds(91);
    let pass2 = process_due_outbox(&app.state, t_attempt2, 50).await.unwrap();
    assert_eq!(pass2.retried, 1);
    assert_eq!(fake_ses.call_count(), 3);
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let row = mail_store::get_outbox_by_id(&mut tx, queued_outbox_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, OutboxStatus::Pending);
        assert_eq!(row.attempts, 2);
        assert_eq!(row.next_attempt_at, Some(t_attempt2 + Duration::seconds(60)));
        tx.rollback().await.unwrap();
    }

    // At +61s after attempt 2, attempt 3 gets 200 -> sent with SES MessageId!
    let t_attempt3 = t_attempt2 + Duration::seconds(61);
    let pass3 = process_due_outbox(&app.state, t_attempt3, 50).await.unwrap();
    assert_eq!(pass3.sent, 1);
    assert_eq!(fake_ses.call_count(), 4);
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let row = mail_store::get_outbox_by_id(&mut tx, queued_outbox_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, OutboxStatus::Sent);
        assert_eq!(row.attempts, 3);
        assert_eq!(row.provider_message_id.as_deref(), Some("01000195-fake-ses-0002"));
        assert!(row.payload.is_none());
        tx.rollback().await.unwrap();
    }

    // 3. Permanent 4xx rejection -> fails outbox row with reason, refunds daily cap, never retried.
    app.set_now(t_attempt3 + Duration::seconds(5));
    let daily_before = {
        let mut tx = app.store.begin(c).await.unwrap();
        let n = mail_store::daily_sent_count(&mut tx, c, app.now().date_naive())
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        n
    };
    fake_ses.push_response(FakeSesResponse {
        status: StatusCode::BAD_REQUEST,
        err_type: Some("MessageRejected"),
        retry_after: None,
        body: json!({ "message": "Email address is not verified." }),
    });

    let err = app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await;
    assert_eq!(code(err), "email_delivery_failed");

    let mut tx = app.store.begin(c).await.unwrap();
    let daily_after = mail_store::daily_sent_count(&mut tx, c, app.now().date_naive())
        .await
        .unwrap();
    assert_eq!(daily_after, daily_before, "4xx rejection must refund daily cap");
    let rows = mail_store::list_outbox_for_record(&mut tx, "invoice", inv_id)
        .await
        .unwrap();
    assert_eq!(rows[0].status, OutboxStatus::Failed);
    assert!(
        rows[0]
            .error
            .as_deref()
            .unwrap()
            .contains("Email address is not verified")
    );
    assert!(rows[0].payload.is_none());
    tx.rollback().await.unwrap();

    // Retry pass finds nothing to retry.
    let pass4 = process_due_outbox(&app.state, app.now() + Duration::hours(1), 50)
        .await
        .unwrap();
    assert_eq!(pass4.examined, 0);
}

#[tokio::test]
async fn crash_after_claim_and_concurrent_delivery_never_send_twice() {
    let _worker_guard = OUTBOX_WORKER_TEST_LOCK.lock().await;
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    app.state.mailer = mailer.clone();

    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    setup_posting_accounts(&app, &owner, c).await;

    let customer = create_customer(&app, &owner, c, "Cascade Lumber", Some("ap@cascade.example.test"), &[]).await;
    let (inv_id, _) = create_and_post_invoice(&app, &owner, c, customer).await;

    // Enqueue via retryable failure so we have a pending row with a real payload.
    mailer.fail_next_error(MailError::Retryable {
        status: Some(503),
        code: Some("ServiceUnavailableException".into()),
        message: "temporary".into(),
        retry_after_secs: Some(30),
    });
    let queued = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    let outbox_id = Uuid::parse_str(queued["outbox_id"].as_str().unwrap()).unwrap();
    assert_eq!(mailer.count(), 0);

    // Simulate a worker claiming the row (`pending -> sending`) and then CRASHING
    // between provider send and final DB commit.
    let t_retry = app.now() + Duration::seconds(60);
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let claimed = mail_store::claim_outbox_for_sending(&mut tx, outbox_id, t_retry)
            .await
            .unwrap()
            .expect("must claim pending row");
        assert_eq!(claimed.status, OutboxStatus::Sending);
        assert_eq!(claimed.attempts, 2);
        tx.commit().await.unwrap();
    }

    // After the simulated crash, neither direct deliver_outbox_row nor process_due_outbox
    // will ever resend that row.
    let res = deliver_outbox_row(
        &app.state,
        c,
        outbox_id,
        t_retry + Duration::seconds(300),
        &DeliveryActor::system(),
    )
    .await
    .unwrap();
    assert_eq!(res, OutboxDeliveryOutcome::AlreadyHandled);

    let pass = process_due_outbox(&app.state, t_retry + Duration::hours(2), 50)
        .await
        .unwrap();
    assert_eq!(pass.examined, 0);
    assert_eq!(mailer.count(), 0, "crashed in-flight row must never be double-sent");

    // Also verify concurrent double-delivery of one pending outbox row only ever sends ONCE.
    mailer.fail_next_error(MailError::Retryable {
        status: Some(503),
        code: Some("ServiceUnavailableException".into()),
        message: "temporary race setup".into(),
        retry_after_secs: Some(30),
    });
    app.set_now(app.now() + Duration::seconds(5));
    let queued_race = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    let race_outbox_id = Uuid::parse_str(queued_race["outbox_id"].as_str().unwrap()).unwrap();
    let t_race = app.now() + Duration::seconds(60);
    let sys = DeliveryActor::system();
    let (r1, r2) = tokio::join!(
        deliver_outbox_row(&app.state, c, race_outbox_id, t_race, &sys),
        deliver_outbox_row(&app.state, c, race_outbox_id, t_race, &sys),
    );
    let sent_count = [r1.unwrap(), r2.unwrap()]
        .iter()
        .filter(|o| matches!(o, OutboxDeliveryOutcome::Sent { .. }))
        .count();
    assert_eq!(sent_count, 1, "concurrent delivery must send strictly once");
    assert_eq!(mailer.count(), 1);

    // Also verify auto_send_on_post commits invoice posting even when SES returns retryable 503.
    TestApp::ok(
        app.run(&owner, c, "settings.update", json!({ "auto_send_on_post": true }))
            .await,
    );
    mailer.fail_next_error(MailError::Retryable {
        status: Some(503),
        code: Some("ServiceUnavailableException".into()),
        message: "ses 503".into(),
        retry_after_secs: Some(30),
    });
    let (inv2_id, posted2) = create_and_post_invoice(&app, &owner, c, customer).await;
    assert_eq!(posted2["invoice"]["status"], "posted");
    assert_eq!(posted2["auto_send"]["queued"], true);
    assert_eq!(posted2["auto_send"]["status"], "pending");

    // Once backoff expires, background retry worker delivers it and marks invoice sent.
    let pass_auto = process_due_outbox(&app.state, app.now() + Duration::seconds(45), 50)
        .await
        .unwrap();
    assert_eq!(pass_auto.sent, 1);
    assert_eq!(mailer.count(), 2);
    let inv2_after = TestApp::ok(app.run(&owner, c, "invoice.get", json!({ "id": inv2_id })).await);
    assert_eq!(inv2_after["invoice"]["last_send_status"], "sent");
    assert!(inv2_after["invoice"]["last_sent_at"].as_str().is_some());
}

#[tokio::test]
async fn ses_sns_webhook_verifies_signatures_confirms_tracks_events_and_suppresses_bounces_complaints() {
    let Some(mut app) = TestApp::new().await else { return };
    let mailer = Arc::new(RecordingMailer::default());
    let fake_sns = Arc::new(FakeSnsHttpClient::new());
    app.state.mailer = mailer.clone();
    app.state.ses_webhook.sns_client = fake_sns.clone();

    let now = app.now();
    let cert_url = "https://sns.us-east-1.amazonaws.com/SimpleNotificationService-test001.pem";
    let signer = TestSnsSigner::generate(cert_url, now - Duration::days(1), now + Duration::days(30));
    fake_sns.insert_cert(cert_url, &signer.cert_pem);

    let expired_cert_url = "https://sns.us-east-1.amazonaws.com/SimpleNotificationService-expired.pem";
    let expired_signer = TestSnsSigner::generate(expired_cert_url, now - Duration::days(60), now - Duration::days(1));
    fake_sns.insert_cert(expired_cert_url, &expired_signer.cert_pem);

    let topic_arn = "arn:aws:sns:us-east-1:123456789012:visibooks-ses-events";

    // 1. Reject invalid SigningCertURL (HTTP, wrong host, subdomain spoof) BEFORE any fetch.
    let base_confirm = SnsEnvelope {
        message_type: "SubscriptionConfirmation".into(),
        message_id: "sns-sub-1".into(),
        topic_arn: topic_arn.into(),
        subject: None,
        message: "Confirm subscription".into(),
        timestamp: "2026-01-15T12:00:00.000Z".into(),
        signature_version: "2".into(),
        signature: String::new(),
        signing_cert_url: cert_url.into(),
        subscribe_url: Some("https://sns.us-east-1.amazonaws.com/?Action=ConfirmSubscription&Token=tok1".into()),
        token: Some("tok1".into()),
    };

    for bad_cert in [
        "http://sns.us-east-1.amazonaws.com/SimpleNotificationService-test001.pem",
        "https://attacker.example.test/cert.pem",
        "https://sns.us-east-1.amazonaws.com.attacker.example.test/cert.pem",
    ] {
        let mut bad = signer.sign_envelope(base_confirm.clone());
        bad.signing_cert_url = bad_cert.into();
        let (st, _) = post_ses_webhook(&app, &serde_json::to_vec(&bad).unwrap()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "must reject cert URL {bad_cert}");
    }

    // 2. Reject tampered signature and expired certificate with 401 Unauthorized.
    let mut tampered = signer.sign_envelope(base_confirm.clone());
    tampered.message = "Tampered message".into();
    let (st, _) = post_ses_webhook(&app, &serde_json::to_vec(&tampered).unwrap()).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let expired_env = expired_signer.sign_envelope(base_confirm.clone());
    let (st, _) = post_ses_webhook(&app, &serde_json::to_vec(&expired_env).unwrap()).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. Valid signed SubscriptionConfirmation (SignatureVersion 2) confirms the subscription.
    let valid_confirm = signer.sign_envelope(base_confirm.clone());
    let (st, body) = post_ses_webhook(&app, &serde_json::to_vec(&valid_confirm).unwrap()).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["confirmed"], true);
    assert_eq!(
        fake_sns.confirmed_urls(),
        vec!["https://sns.us-east-1.amazonaws.com/?Action=ConfirmSubscription&Token=tok1"]
    );

    // 4. SubscriptionConfirmation with non-SNS SubscribeURL is rejected even if signed.
    let mut bad_sub = base_confirm.clone();
    bad_sub.subscribe_url = Some("https://evil.example.test/steal".into());
    let bad_sub_signed = signer.sign_envelope(bad_sub);
    let (st, _) = post_ses_webhook(&app, &serde_json::to_vec(&bad_sub_signed).unwrap()).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 5. Create company, invoice, and send email -> track Delivery, Open, Click, Transient Bounce, Permanent Bounce, Complaint.
    let owner = app.person("Owner").await;
    let c = app.company(&owner).await;
    let other_c = app.company(&owner).await;
    app.open_books(&owner, c, "2025-01-01").await;
    app.open_books(&owner, other_c, "2025-01-01").await;
    setup_posting_accounts(&app, &owner, c).await;
    setup_posting_accounts(&app, &owner, other_c).await;

    let customer = create_customer(
        &app,
        &owner,
        c,
        "Riverfront Builders",
        Some("bounced@riverfront.example.test"),
        &["backup@riverfront.example.test"],
    )
    .await;
    let (inv_id, _) = create_and_post_invoice(&app, &owner, c, customer).await;
    let sent = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    let ses_msg_id = sent["provider_message_id"].as_str().unwrap().to_owned();
    let outbox_id = Uuid::parse_str(sent["outbox_id"].as_str().unwrap()).unwrap();

    // Helper to build a signed Notification envelope.
    let make_notif = |sns_id: &str, sig_ver: &str, ses_payload: Value| {
        signer.sign_envelope(SnsEnvelope {
            message_type: "Notification".into(),
            message_id: sns_id.into(),
            topic_arn: topic_arn.into(),
            subject: Some("Amazon SES Email Event Notification".into()),
            message: ses_payload.to_string(),
            timestamp: "2026-01-15T12:05:00.000Z".into(),
            signature_version: sig_ver.into(),
            signature: String::new(),
            signing_cert_url: cert_url.into(),
            subscribe_url: None,
            token: None,
        })
    };

    // 5a. Delivery notification (SignatureVersion "1" SHA1WithRSA also verified!).
    let delivery_env = make_notif(
        "sns-deliv-1",
        "1",
        json!({
            "eventType": "Delivery",
            "mail": {
                "messageId": ses_msg_id,
                "destination": ["bounced@riverfront.example.test", "backup@riverfront.example.test"],
                "headers": [{ "name": HEADER_INVOICE_ID, "value": inv_id.to_string() }]
            },
            "delivery": {
                "timestamp": "2026-01-15T12:05:00Z",
                "recipients": ["backup@riverfront.example.test"]
            }
        }),
    );
    let (st, body) = post_ses_webhook(&app, &serde_json::to_vec(&delivery_env).unwrap()).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["duplicate"], false);
    assert_eq!(body["recorded_event"], "email_delivered");

    // Duplicate SNS MessageId is idempotent.
    let (st, dup_body) = post_ses_webhook(&app, &serde_json::to_vec(&delivery_env).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dup_body["duplicate"], true);

    // 5b. Open and Click notifications.
    let open_env = make_notif(
        "sns-open-1",
        "2",
        json!({
            "eventType": "Open",
            "mail": { "messageId": ses_msg_id, "destination": ["backup@riverfront.example.test"] },
            "open": {
                "ipAddress": "198.51.100.10",
                "userAgent": "ExampleMail/1.0",
                "timestamp": "2026-01-15T12:06:00Z"
            }
        }),
    );
    let (st, body) = post_ses_webhook(&app, &serde_json::to_vec(&open_env).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["recorded_event"], "email_opened");

    let click_env = make_notif(
        "sns-click-1",
        "2",
        json!({
            "eventType": "Click",
            "mail": { "messageId": ses_msg_id, "destination": ["backup@riverfront.example.test"] },
            "click": {
                "link": "https://books.example.test/public/pay/tok",
                "timestamp": "2026-01-15T12:07:00Z"
            }
        }),
    );
    let (st, body) = post_ses_webhook(&app, &serde_json::to_vec(&click_env).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["recorded_event"], "email_link_clicked");

    // 5c. Transient bounce records email_bounced but does NOT suppress the address.
    let soft_bounce_env = make_notif(
        "sns-soft-bounce-1",
        "2",
        json!({
            "eventType": "Bounce",
            "mail": { "messageId": ses_msg_id, "destination": ["backup@riverfront.example.test"] },
            "bounce": {
                "bounceType": "Transient",
                "bounceSubType": "MailboxFull",
                "bouncedRecipients": [{ "emailAddress": "backup@riverfront.example.test" }],
                "timestamp": "2026-01-15T12:08:00Z"
            }
        }),
    );
    let (st, body) = post_ses_webhook(&app, &serde_json::to_vec(&soft_bounce_env).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["suppressed"], json!([]));

    // 5d. Permanent bounce records email_bounced, updates outbox delivery_status, and suppresses address.
    let hard_bounce_env = make_notif(
        "sns-hard-bounce-1",
        "2",
        json!({
            "eventType": "Bounce",
            "mail": { "messageId": ses_msg_id, "destination": ["bounced@riverfront.example.test"] },
            "bounce": {
                "bounceType": "Permanent",
                "bounceSubType": "General",
                "bouncedRecipients": [{
                    "emailAddress": "BOUNCED@riverfront.example.test",
                    "diagnosticCode": "smtp; 550 5.1.1 user unknown"
                }],
                "timestamp": "2026-01-15T12:09:00Z"
            }
        }),
    );
    let (st, body) = post_ses_webhook(&app, &serde_json::to_vec(&hard_bounce_env).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["recorded_event"], "email_bounced");
    assert_eq!(body["suppressed"], json!(["bounced@riverfront.example.test"]));

    // Inspect outbox row and invoice event log.
    {
        let mut tx = app.store.begin(c).await.unwrap();
        let row = mail_store::get_outbox_by_id(&mut tx, outbox_id).await.unwrap().unwrap();
        assert_eq!(row.delivery_status, Some(DeliveryStatus::Bounced));
        assert!(row.delivered_at.is_some());
        assert!(row.bounced_at.is_some());
        assert!(row.error.as_deref().unwrap().contains("550 5.1.1 user unknown"));
        tx.rollback().await.unwrap();
    }

    let evs = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let kinds: Vec<&str> = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["entity_id"] == inv_id.to_string())
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"email_delivered"), "{kinds:?}");
    assert!(kinds.contains(&"email_opened"), "{kinds:?}");
    assert!(kinds.contains(&"email_link_clicked"), "{kinds:?}");
    assert!(kinds.contains(&"email_bounced"), "{kinds:?}");

    // 5e. Suppressed address is blocked on future sends!
    // Sending ONLY to the suppressed address is refused with `recipient_suppressed` (no send, no cap burn).
    let count_before = mailer.count();
    let err = app
        .preview(
            &owner,
            c,
            "invoice.send",
            json!({ "id": inv_id, "to": ["bounced@riverfront.example.test"] }),
        )
        .await;
    assert_eq!(code(err), "recipient_suppressed");
    assert_eq!(mailer.count(), count_before);

    // Sending to contact defaults (`bounced@` + `backup@`) filters out `bounced@` and sends ONLY to `backup@`.
    app.set_now(app.now() + Duration::seconds(5));
    let sent2 = TestApp::ok(app.confirm(&owner, c, "invoice.send", json!({ "id": inv_id })).await);
    assert_eq!(sent2["recipients"], json!(["backup@riverfront.example.test"]));
    assert_eq!(
        sent2["suppressed_recipients"],
        json!(["bounced@riverfront.example.test"])
    );
    assert_eq!(mailer.sent().last().unwrap().to, vec!["backup@riverfront.example.test"]);

    // 5f. Complaint suppresses address globally across companies.
    let msg2_id = sent2["provider_message_id"].as_str().unwrap().to_owned();
    let complaint_env = make_notif(
        "sns-complaint-1",
        "2",
        json!({
            "eventType": "Complaint",
            "mail": { "messageId": msg2_id, "destination": ["backup@riverfront.example.test"] },
            "complaint": {
                "complaintFeedbackType": "abuse",
                "complainedRecipients": [{ "emailAddress": "backup@riverfront.example.test" }],
                "timestamp": "2026-01-15T12:10:00Z"
            }
        }),
    );
    let (st, body) = post_ses_webhook(&app, &serde_json::to_vec(&complaint_env).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["recorded_event"], "email_complaint");
    assert_eq!(body["suppressed"], json!(["backup@riverfront.example.test"]));

    // Another company trying to send to `backup@riverfront.example.test` is also suppressed.
    let other_cust = create_customer(
        &app,
        &owner,
        other_c,
        "Other Customer",
        Some("backup@riverfront.example.test"),
        &[],
    )
    .await;
    let (other_inv, _) = create_and_post_invoice(&app, &owner, other_c, other_cust).await;
    assert_eq!(
        code(
            app.preview(&owner, other_c, "invoice.send", json!({ "id": other_inv }))
                .await
        ),
        "recipient_suppressed"
    );

    // Auto-send on post with a suppressed recipient still commits posting and records failed status without calling SES.
    TestApp::ok(
        app.run(&owner, other_c, "settings.update", json!({ "auto_send_on_post": true }))
            .await,
    );
    let sends_before_auto = mailer.count();
    let (_other_inv2, other_posted2) = create_and_post_invoice(&app, &owner, other_c, other_cust).await;
    assert_eq!(other_posted2["invoice"]["status"], "posted");
    assert_eq!(other_posted2["invoice"]["last_send_status"], "failed");
    assert!(
        other_posted2["invoice"]["last_send_error"]
            .as_str()
            .unwrap()
            .contains("recipient_suppressed")
    );
    assert_eq!(mailer.count(), sends_before_auto);

    // Verify suppression reasons in DB.
    {
        let mut tx = app.store.begin_unscoped().await.unwrap();
        let blocked = mail_store::suppressed_addresses(
            &mut tx,
            &[
                "bounced@riverfront.example.test".into(),
                "backup@riverfront.example.test".into(),
                "clean@riverfront.example.test".into(),
            ],
        )
        .await
        .unwrap();
        assert_eq!(blocked.len(), 2);
        let reason_bounce: String = sqlx::query_scalar(
            "SELECT reason FROM email_suppressions WHERE email_lower = 'bounced@riverfront.example.test'",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(reason_bounce, SuppressionReason::HardBounce.as_str());
        let reason_complaint: String = sqlx::query_scalar(
            "SELECT reason FROM email_suppressions WHERE email_lower = 'backup@riverfront.example.test'",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(reason_complaint, SuppressionReason::Complaint.as_str());
        tx.rollback().await.unwrap();
    }

    // 6. Ported from `spec/requests/webhooks/ses_spec.rb`: tracked statement email delivery event.
    let stmt_cust = create_customer(
        &app,
        &owner,
        c,
        "Coastal Builders",
        Some("statements@coastal.example.test"),
        &[],
    )
    .await;
    let stmt_sent = TestApp::ok(
        app.run(&owner, c, "contact_statement.send", json!({ "contact_id": stmt_cust }))
            .await,
    );
    let stmt_event_id = stmt_sent["event_id"].as_i64().unwrap();
    let stmt_ses_id = stmt_sent["provider_message_id"].as_str().unwrap().to_owned();

    let stmt_deliv_env = make_notif(
        "sns-stmt-deliv-1",
        "2",
        json!({
            "eventType": "Delivery",
            "mail": {
                "messageId": stmt_ses_id,
                "destination": ["statements@coastal.example.test"],
                "headers": [
                    { "name": "X-VisiBooks-Statement-Send-Event-Id", "value": stmt_event_id.to_string() }
                ]
            },
            "delivery": {
                "timestamp": "2026-01-15T12:15:00Z",
                "recipients": ["statements@coastal.example.test"]
            }
        }),
    );
    let (st, body) = post_ses_webhook(&app, &serde_json::to_vec(&stmt_deliv_env).unwrap()).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["recorded_event"], "statement_email_delivered");

    let evs2 = TestApp::ok(app.run(&owner, c, "event.list", empty()).await);
    let stmt_deliv_ev = evs2["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "statement_email_delivered")
        .expect("statement_email_delivered event must exist");
    assert_eq!(stmt_deliv_ev["payload"]["statement_send_event_id"], stmt_event_id);
    assert_eq!(stmt_deliv_ev["payload"]["contact_name"], "Coastal Builders");
    assert_eq!(stmt_deliv_ev["payload"]["recipient"], "statements@coastal.example.test");
    assert_eq!(stmt_deliv_ev["payload"]["ses_message_id"], stmt_ses_id);

    // 7. TopicArn allowlist rejects messages from untrusted topics with 403 Forbidden.
    app.state.ses_webhook.allowed_topic_arns = vec!["arn:aws:sns:us-east-1:123456789012:only-this-topic".into()];
    let disallowed = make_notif(
        "sns-disallowed-1",
        "2",
        json!({
            "eventType": "Delivery",
            "mail": { "messageId": stmt_ses_id, "destination": ["statements@coastal.example.test"] }
        }),
    );
    let (st, _) = post_ses_webhook(&app, &serde_json::to_vec(&disallowed).unwrap()).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}
