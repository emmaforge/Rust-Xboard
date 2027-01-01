use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::Utc;
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::{Generate, PrivateKey};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use xboard_core::payments::alipay_f2f::AlipayF2fGateway;
use xboard_core::payments::{
    NotifyOutcome, NotifyRequest, PaymentContext, PaymentGateway, PaymentGatewayRegistry,
    encode_form_sorted, hmac_sha256_hex, hmac_sha512_hex, join_raw_sorted, md5_hex,
};

async fn spawn_mock_http_server<F>(handler: F) -> String
where
    F: Fn(String, String) -> (u16, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
                let first_line = head.lines().next().unwrap_or("").to_string();
                let (status, resp_body) = h(first_line, body.to_string());
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    format!("http://{addr}")
}

fn sample_ctx(trade_no: &str, cents: i64) -> PaymentContext {
    PaymentContext {
        trade_no: trade_no.to_string(),
        total_amount: cents,
        user_id: 42,
        notify_url: "https://panel.example.com/api/v1/guest/payment/notify/EPay/uuid-1".to_string(),
        return_url: format!("https://panel.example.com/orders/{trade_no}"),
        app_name: "XboardRust".to_string(),
    }
}

#[tokio::test]
async fn registry_resolves_all_7_built_in_gateways_and_aliases() {
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    assert_eq!(reg.list_descriptors().len(), 7);

    for name in [
        "EPay",
        "epay",
        "AlipayF2F",
        "alipay_f2f",
        "StripeCheckout",
        "stripe",
        "StripeCredit",
        "BTCPay",
        "btcpay",
        "Coinbase",
        "CoinPayments",
        "MGate",
        "mgate",
    ] {
        assert!(reg.resolve(name).is_some(), "should resolve {name}");
    }
}

#[tokio::test]
async fn epay_pay_and_verify_notify_roundtrip() {
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("EPay").unwrap();
    let cfg = json!({
        "url": "https://epay.example.com",
        "pid": "10086",
        "key": "epay_secret_key_xyz",
        "type": "alipay"
    });

    let pay = gw
        .pay(&sample_ctx("ORD-EPAY-01", 1990), &cfg)
        .await
        .unwrap();
    assert_eq!(pay.pay_type, 1);
    let url = pay.data.as_str().unwrap();
    assert!(url.starts_with("https://epay.example.com/submit.php?"));
    assert!(url.contains("money=19.9"));
    assert!(url.contains("sign_type=MD5"));

    // Valid callback
    let mut params = BTreeMap::from([
        ("pid".to_string(), "10086".to_string()),
        ("trade_no".to_string(), "EPAY_CB_999".to_string()),
        ("out_trade_no".to_string(), "ORD-EPAY-01".to_string()),
        ("type".to_string(), "alipay".to_string()),
        ("name".to_string(), "ORD-EPAY-01".to_string()),
        ("money".to_string(), "19.90".to_string()),
        ("trade_status".to_string(), "TRADE_SUCCESS".to_string()),
    ]);
    let sign = md5_hex(format!("{}epay_secret_key_xyz", join_raw_sorted(&params)).as_bytes());
    params.insert("sign".to_string(), sign);
    params.insert("sign_type".to_string(), "MD5".to_string());

    let outcome = gw
        .verify_notify(
            &NotifyRequest {
                query: params.clone(),
                ..Default::default()
            },
            &cfg,
        )
        .await
        .unwrap();
    match outcome {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-EPAY-01");
            assert_eq!(v.callback_no, "EPAY_CB_999");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }

    // Tampered sign must fail
    params.insert("sign".to_string(), "deadbeef".to_string());
    assert!(
        gw.verify_notify(
            &NotifyRequest {
                query: params,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .is_err()
    );
}

/// Signing-oracle / canonical-injection regression: EPay signs raw
/// `k=v&k=v` + secret, so a checkout field containing `&trade_status=...`
/// (the PHP original steered `return_url` from the Referer host) would
/// produce a signature replayable as a forged TRADE_SUCCESS callback.
/// `pay` must refuse to sign such a string, and `verify_notify` must
/// refuse parameter sets whose values contain `&`/`=` even when the
/// signature is valid for that exact canonical string.
#[tokio::test]
async fn epay_signing_oracle_canonical_injection_rejected() {
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("EPay").unwrap();
    let cfg = json!({
        "url": "https://epay.example.com",
        "pid": "10086",
        "key": "epay_secret_key_xyz",
        "type": "alipay"
    });

    // Injected return_url: pay must fail closed, never emit a signature.
    let mut ctx = sample_ctx("ORD-EPAY-02", 1990);
    ctx.return_url =
        "https://evil.example&trade_status=TRADE_SUCCESS&trade_no=FORGED/orders/ORD-EPAY-02"
            .to_string();
    assert!(gw.pay(&ctx, &cfg).await.is_err());

    // Injected notify_url likewise.
    let mut ctx = sample_ctx("ORD-EPAY-02", 1990);
    ctx.notify_url = "https://panel.example.com/notify&money=0.01".to_string();
    assert!(gw.pay(&ctx, &cfg).await.is_err());

    // Callback whose value embeds a second parameter, signed correctly
    // for that ambiguous canonical string: still rejected.
    let mut params = BTreeMap::from([
        ("pid".to_string(), "10086".to_string()),
        ("trade_no".to_string(), "EPAY_CB_1000".to_string()),
        ("out_trade_no".to_string(), "ORD-EPAY-02".to_string()),
        ("type".to_string(), "alipay".to_string()),
        (
            "name".to_string(),
            "x&trade_status=TRADE_SUCCESS".to_string(),
        ),
        ("money".to_string(), "19.90".to_string()),
        ("trade_status".to_string(), "TRADE_SUCCESS".to_string()),
    ]);
    let sign = md5_hex(format!("{}epay_secret_key_xyz", join_raw_sorted(&params)).as_bytes());
    params.insert("sign".to_string(), sign);
    params.insert("sign_type".to_string(), "MD5".to_string());
    assert!(
        gw.verify_notify(
            &NotifyRequest {
                query: params,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn epay_pay_entry_path_return_url_query_stripped() {
    // Regression: on an entry-path site the human return link is a
    // hash route carrying `?trade_no=...`; its `=` must not trip the
    // signing-oracle guard and break every EPay checkout. The query
    // is stripped before signing, landing on the orders list.
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("EPay").unwrap();
    let cfg = json!({
        "url": "https://epay.example.com",
        "pid": "10086",
        "key": "epay_secret_key_xyz",
        "type": "alipay"
    });

    let mut ctx = sample_ctx("ORD-EPAY-03", 1990);
    ctx.return_url = "https://panel.example.com/entry/#/orders?trade_no=ORD-EPAY-03".to_string();
    let pay = gw.pay(&ctx, &cfg).await.unwrap();
    let url = pay.data.as_str().unwrap();
    // return_url is form-encoded in the redirect; the stripped form
    // keeps the hash route and drops the trade_no query entirely.
    assert!(url.contains("return_url=https%3A%2F%2Fpanel.example.com%2Fentry%2F%23%2Forders"));
    assert!(!url.contains("trade_no%3D"));
}

#[tokio::test]
async fn alipay_f2f_rsa2_sign_precreate_and_verify_notify() {
    // Generate real RSA keypair in pure Rust (zero openssl-sys)
    let private_key = PrivateKey::generate();
    let public_key = private_key.to_public_key();
    let priv_pem = private_key.to_pkcs8_pem(LineEnding::LF).unwrap();
    let pub_pem = public_key.to_public_key_pem(LineEnding::LF).unwrap();

    let mock_url = spawn_mock_http_server(|first_line, _body| {
        assert!(first_line.contains("alipay.trade.precreate"));
        assert!(first_line.contains("sign_type=RSA2"));
        (
            200,
            json!({
                "alipay_trade_precreate_response": {
                    "code": "10000",
                    "msg": "Success",
                    "qr_code": "https://qr.alipay.com/bax0123456789"
                }
            })
            .to_string(),
        )
    })
    .await;

    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("AlipayF2F").unwrap();
    let cfg = json!({
        "app_id": "2026000100010001",
        "private_key": priv_pem.as_str(),
        "public_key": pub_pem.as_str(),
        "product_name": "Pro Plan",
        "gateway_url": mock_url,
    });

    let pay = gw.pay(&sample_ctx("ORD-ALI-01", 2500), &cfg).await.unwrap();
    assert_eq!(pay.pay_type, 0);
    assert_eq!(
        pay.data.as_str().unwrap(),
        "https://qr.alipay.com/bax0123456789"
    );

    // Sign valid Alipay RSA2 notify callback
    let mut cb_params = BTreeMap::from([
        ("app_id".to_string(), "2026000100010001".to_string()),
        ("out_trade_no".to_string(), "ORD-ALI-01".to_string()),
        ("trade_no".to_string(), "202612012200148888".to_string()),
        ("trade_status".to_string(), "TRADE_SUCCESS".to_string()),
        ("total_amount".to_string(), "25.00".to_string()),
    ]);
    let sign_data = join_raw_sorted(&cb_params);
    let sig = AlipayF2fGateway::sign_rsa(&private_key, "RSA2", &sign_data).unwrap();
    cb_params.insert("sign".to_string(), sig);
    cb_params.insert("sign_type".to_string(), "RSA2".to_string());

    let outcome = gw
        .verify_notify(
            &NotifyRequest {
                form: cb_params.clone(),
                ..Default::default()
            },
            &cfg,
        )
        .await
        .unwrap();
    match outcome {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-ALI-01");
            assert_eq!(v.callback_no, "202612012200148888");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }

    // Tampered amount must fail RSA2 verification
    cb_params.insert("total_amount".to_string(), "0.01".to_string());
    assert!(
        gw.verify_notify(
            &NotifyRequest {
                form: cb_params,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn stripe_checkout_session_and_webhook_hmac_verification() {
    let mock_base = spawn_mock_http_server(|first_line, body| {
        assert!(first_line.starts_with("POST /v1/checkout/sessions"));
        assert!(body.contains("unit_amount%5D=3990"));
        assert!(body.contains("metadata%5Bout_trade_no%5D=ORD-STR-01"));
        (
            200,
            json!({
                "id": "cs_test_123",
                "url": "https://checkout.stripe.com/c/pay/cs_test_123"
            })
            .to_string(),
        )
    })
    .await;

    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("Stripe").unwrap();
    let cfg = json!({
        "stripe_sk_live": "sk_test_secret",
        "stripe_pk_live": "pk_test_public",
        "stripe_webhook_key": "whsec_test_signing_key",
        "currency": "cny",
        "payment_method_types": "card,alipay",
        "stripe_api_base": mock_base,
    });

    let pay = gw.pay(&sample_ctx("ORD-STR-01", 3990), &cfg).await.unwrap();
    assert_eq!(pay.pay_type, 1);
    assert_eq!(
        pay.data.as_str().unwrap(),
        "https://checkout.stripe.com/c/pay/cs_test_123"
    );

    let event_body = json!({
        "id": "evt_1",
        "type": "checkout.session.completed",
        "data": {
            "object": {
                "id": "cs_test_123",
                "payment_intent": "pi_3ABC",
                "payment_status": "paid",
                "amount_total": 3990,
                "currency": "cny",
                "client_reference_id": "ORD-STR-01",
                "metadata": { "out_trade_no": "ORD-STR-01" }
            }
        }
    })
    .to_string();

    let ts = Utc::now().timestamp();
    let signed = format!("{ts}.{event_body}");
    let v1 = hmac_sha256_hex(b"whsec_test_signing_key", signed.as_bytes()).unwrap();

    let req = NotifyRequest {
        headers: HashMap::from([("stripe-signature".to_string(), format!("t={ts},v1={v1}"))]),
        raw_body: event_body.as_bytes().to_vec(),
        ..Default::default()
    };
    match gw.verify_notify(&req, &cfg).await.unwrap() {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-STR-01");
            assert_eq!(v.callback_no, "pi_3ABC");
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Expired timestamp replay (>300s old) must be rejected
    let stale_ts = ts - 600;
    let stale_v1 = hmac_sha256_hex(
        b"whsec_test_signing_key",
        format!("{stale_ts}.{event_body}").as_bytes(),
    )
    .unwrap();
    let stale_req = NotifyRequest {
        headers: HashMap::from([(
            "stripe-signature".to_string(),
            format!("t={stale_ts},v1={stale_v1}"),
        )]),
        raw_body: event_body.into_bytes(),
        ..Default::default()
    };
    assert!(gw.verify_notify(&stale_req, &cfg).await.is_err());
}

#[tokio::test]
async fn ak_a1_stripe_payment_intent_succeeded_is_backup_settler() {
    // AK-A1: `pay()` stamps the trade number onto the PaymentIntent
    // (`payment_intent_data.metadata`), so a `payment_intent.succeeded`
    // webhook can settle the order when the `checkout.session.completed`
    // delivery is lost. The backup uses the PaymentIntent id as
    // `callback_no` — the same id the session branch uses — so it stays
    // idempotent. `charge.succeeded` must stay unaccepted: a Charge
    // event would settle under the Charge id (`ch_…`), a different id
    // for the same payment.
    let mock_base = spawn_mock_http_server(|first_line, body| {
        assert!(first_line.starts_with("POST /v1/checkout/sessions"));
        assert!(body.contains("payment_intent_data%5Bmetadata%5D%5Bout_trade_no%5D=ORD-STR-A1"));
        assert!(body.contains("payment_intent_data%5Bmetadata%5D%5Buser_id%5D=42"));
        (
            200,
            json!({
                "id": "cs_test_a1",
                "url": "https://checkout.stripe.com/c/pay/cs_test_a1"
            })
            .to_string(),
        )
    })
    .await;

    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("Stripe").unwrap();
    let cfg = json!({
        "stripe_sk_live": "sk_test_secret",
        "stripe_pk_live": "pk_test_public",
        "stripe_webhook_key": "whsec_test_signing_key",
        "currency": "cny",
        "payment_method_types": "card,alipay",
        "stripe_api_base": mock_base,
    });

    let pay = gw.pay(&sample_ctx("ORD-STR-A1", 3990), &cfg).await.unwrap();
    assert_eq!(
        pay.data.as_str().unwrap(),
        "https://checkout.stripe.com/c/pay/cs_test_a1"
    );

    let sign = |body: &str| {
        let ts = Utc::now().timestamp();
        let v1 =
            hmac_sha256_hex(b"whsec_test_signing_key", format!("{ts}.{body}").as_bytes()).unwrap();
        NotifyRequest {
            headers: HashMap::from([("stripe-signature".to_string(), format!("t={ts},v1={v1}"))]),
            raw_body: body.as_bytes().to_vec(),
            ..Default::default()
        }
    };

    // The backup settler: PI succeeded with the stamped metadata
    // verifies, with callback_no = the PI id (same as the session
    // branch would use).
    let pi_body = json!({
        "id": "evt_pi_a1",
        "type": "payment_intent.succeeded",
        "data": {
            "object": {
                "id": "pi_3ABC",
                "amount_received": 3990,
                "currency": "cny",
                "metadata": { "out_trade_no": "ORD-STR-A1" }
            }
        }
    })
    .to_string();
    match gw.verify_notify(&sign(&pi_body), &cfg).await.unwrap() {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-STR-A1");
            assert_eq!(v.callback_no, "pi_3ABC");
            assert_eq!(v.paid_amount_cents, 3990);
        }
        other => panic!("payment_intent.succeeded must settle now: {other:?}"),
    }

    // A PI event without the stamped metadata still fails closed.
    let pi_no_meta = json!({
        "id": "evt_pi_nometa",
        "type": "payment_intent.succeeded",
        "data": {
            "object": {
                "id": "pi_3DEF",
                "amount_received": 3990,
                "currency": "cny",
                "metadata": {}
            }
        }
    })
    .to_string();
    assert!(
        gw.verify_notify(&sign(&pi_no_meta), &cfg).await.is_err(),
        "PI event without out_trade_no must still fail closed"
    );

    // HARD GUARD: `charge.succeeded` stays unaccepted even with
    // metadata present (Stripe copies PI metadata to the Charge) —
    // it must be Ignored, never Verified.
    let charge_body = json!({
        "id": "evt_ch_a1",
        "type": "charge.succeeded",
        "data": {
            "object": {
                "id": "ch_3ABC",
                "amount": 3990,
                "currency": "cny",
                "metadata": { "out_trade_no": "ORD-STR-A1" }
            }
        }
    })
    .to_string();
    assert!(
        matches!(
            gw.verify_notify(&sign(&charge_body), &cfg).await.unwrap(),
            NotifyOutcome::Ignored { .. }
        ),
        "charge.succeeded must stay ignored, not settle under the Charge id"
    );

    // AO-L2 = AQ-L3: a session event WITHOUT `payment_intent`
    // must fall back to `trade_no` for `callback_no`, never to the
    // session id — otherwise the same payment would settle under
    // `cs_…` here and under `pi_…` on the PI path, tripping a
    // spurious `duplicate_payment_after_complete` reconciliation.
    let session_no_pi = json!({
        "id": "evt_cs_nopi",
        "type": "checkout.session.completed",
        "data": {
            "object": {
                "id": "cs_test_nopi",
                "payment_status": "paid",
                "amount_total": 3990,
                "currency": "cny",
                "metadata": { "out_trade_no": "ORD-STR-A1" }
            }
        }
    })
    .to_string();
    match gw.verify_notify(&sign(&session_no_pi), &cfg).await.unwrap() {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-STR-A1");
            assert_eq!(
                v.callback_no, "ORD-STR-A1",
                "missing payment_intent must fall back to trade_no, not the session id"
            );
            assert_eq!(v.paid_amount_cents, 3990);
        }
        other => panic!("session without payment_intent must still verify: {other:?}"),
    }
}

#[tokio::test]
async fn ar_at_stripe_user_id_extraction_and_wrong_currency_still_verifies() {
    // AR-F2: a Stripe callback whose currency differs from live
    // config still verifies (AQ-L2 advisory warn, not 400) — in
    // both the session and the PI branch.
    // F-AT-1 (driver level): `VerifiedNotify.user_id` carries the
    // stamped `metadata.user_id` (Some(42)) and None when the key
    // is absent.
    // F-AT-7: a present-but-malformed `metadata.user_id` maps to
    // the mismatch sentinel (`i64::MIN`, never a real owner)
    // instead of silently skipping the check.
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("Stripe").unwrap();
    let cfg = json!({
        "stripe_sk_live": "sk_test_secret",
        "stripe_pk_live": "pk_test_public",
        "stripe_webhook_key": "whsec_test_signing_key",
        "currency": "cny",
        "payment_method_types": "card,alipay",
    });

    let sign = |body: &str| {
        let ts = Utc::now().timestamp();
        let v1 =
            hmac_sha256_hex(b"whsec_test_signing_key", format!("{ts}.{body}").as_bytes()).unwrap();
        NotifyRequest {
            headers: HashMap::from([("stripe-signature".to_string(), format!("t={ts},v1={v1}"))]),
            raw_body: body.as_bytes().to_vec(),
            ..Default::default()
        }
    };

    // Session event, wrong currency (USD vs CNY config) + stamped user 42.
    let session_usd = json!({
        "id": "evt_cs_usd",
        "type": "checkout.session.completed",
        "data": {
            "object": {
                "id": "cs_test_usd",
                "payment_intent": "pi_3USD",
                "payment_status": "paid",
                "amount_total": 3990,
                "currency": "usd",
                "metadata": { "out_trade_no": "ORD-STR-U1", "user_id": "42" }
            }
        }
    })
    .to_string();
    match gw.verify_notify(&sign(&session_usd), &cfg).await.unwrap() {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-STR-U1");
            assert_eq!(v.callback_no, "pi_3USD");
            assert_eq!(v.user_id, Some(42));
        }
        other => panic!("wrong-currency session must still verify: {other:?}"),
    }

    // PI event, wrong currency + stamped user 42.
    let pi_usd = json!({
        "id": "evt_pi_usd",
        "type": "payment_intent.succeeded",
        "data": {
            "object": {
                "id": "pi_3USD",
                "amount_received": 3990,
                "currency": "usd",
                "metadata": { "out_trade_no": "ORD-STR-U1", "user_id": "42" }
            }
        }
    })
    .to_string();
    match gw.verify_notify(&sign(&pi_usd), &cfg).await.unwrap() {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-STR-U1");
            assert_eq!(v.callback_no, "pi_3USD");
            assert_eq!(v.user_id, Some(42));
        }
        other => panic!("wrong-currency PI must still verify: {other:?}"),
    }

    // Session without a stamped user id: None (old sessions skip).
    let session_no_uid = json!({
        "id": "evt_cs_nouid",
        "type": "checkout.session.completed",
        "data": {
            "object": {
                "id": "cs_test_nouid",
                "payment_intent": "pi_3NOUID",
                "payment_status": "paid",
                "amount_total": 3990,
                "currency": "cny",
                "metadata": { "out_trade_no": "ORD-STR-U1" }
            }
        }
    })
    .to_string();
    match gw
        .verify_notify(&sign(&session_no_uid), &cfg)
        .await
        .unwrap()
    {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.user_id, None);
        }
        other => panic!("unstamped session must still verify: {other:?}"),
    }

    // Malformed stamped user ids fail closed to the sentinel.
    // AU-L4: the PI branch shares `metadata_user_id` with the
    // session branch, so pin it too — a PI-only regression would
    // otherwise pass the suite.
    for bad in ["abc", "2.0", "99999999999999999999999"] {
        let session_bad = json!({
            "id": format!("evt_cs_bad_{bad}"),
            "type": "checkout.session.completed",
            "data": {
                "object": {
                    "id": "cs_test_bad",
                    "payment_intent": "pi_3BAD",
                    "payment_status": "paid",
                    "amount_total": 3990,
                    "currency": "cny",
                    "metadata": { "out_trade_no": "ORD-STR-U1", "user_id": bad }
                }
            }
        })
        .to_string();
        match gw.verify_notify(&sign(&session_bad), &cfg).await.unwrap() {
            NotifyOutcome::Verified(v) => {
                assert_eq!(
                    v.user_id,
                    Some(i64::MIN),
                    "malformed user_id {bad} must map to the mismatch sentinel"
                );
            }
            other => {
                panic!("malformed user_id {bad} must still verify (as a mismatch): {other:?}")
            }
        }
        let pi_bad = json!({
            "id": format!("evt_pi_bad_{bad}"),
            "type": "payment_intent.succeeded",
            "data": {
                "object": {
                    "id": "pi_3BAD",
                    "amount_received": 3990,
                    "currency": "cny",
                    "metadata": { "out_trade_no": "ORD-STR-U1", "user_id": bad }
                }
            }
        })
        .to_string();
        match gw.verify_notify(&sign(&pi_bad), &cfg).await.unwrap() {
            NotifyOutcome::Verified(v) => {
                assert_eq!(
                    v.user_id,
                    Some(i64::MIN),
                    "malformed user_id {bad} on the PI branch must map to the mismatch sentinel"
                );
            }
            other => {
                panic!(
                    "malformed user_id {bad} on the PI branch must still verify (as a mismatch): {other:?}"
                )
            }
        }
    }
}

#[tokio::test]
async fn btcpay_coinbase_coinpayments_and_mgate_roundtrip() {
    // 1. BTCPay mock server (handles both POST invoice creation and GET invoice lookup)
    let btcpay_base = spawn_mock_http_server(|first_line, _body| {
        if first_line.starts_with("POST /api/v1/stores/store-1/invoices") {
            (
                200,
                json!({"id": "inv_btc_1", "checkoutLink": "https://btc.example.com/i/inv_btc_1"})
                    .to_string(),
            )
        } else {
            (
                200,
                json!({
                    "id": "inv_btc_1",
                    "status": "Settled",
                    "amount": "50.00",
                    "currency": "CNY",
                    "metadata": {"orderId": "ORD-BTC-01"}
                })
                .to_string(),
            )
        }
    })
    .await;

    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let btc_gw = reg.resolve("BTCPay").unwrap();
    let btc_cfg = json!({
        "btcpay_url": format!("{btcpay_base}/"),
        "btcpay_storeId": "store-1",
        "btcpay_api_key": "btc_api_key",
        "btcpay_webhook_key": "btc_wh_secret"
    });
    let btc_pay = btc_gw
        .pay(&sample_ctx("ORD-BTC-01", 5000), &btc_cfg)
        .await
        .unwrap();
    assert_eq!(
        btc_pay.data.as_str().unwrap(),
        "https://btc.example.com/i/inv_btc_1"
    );

    let btc_body = json!({"invoiceId": "inv_btc_1", "type": "InvoiceSettled"}).to_string();
    let btc_sig = format!(
        "sha256={}",
        hmac_sha256_hex(b"btc_wh_secret", btc_body.as_bytes()).unwrap()
    );
    let req = NotifyRequest {
        headers: HashMap::from([("btcpay-sig".to_string(), btc_sig)]),
        raw_body: btc_body.into_bytes(),
        ..Default::default()
    };
    let btc_verify = btc_gw.verify_notify(&req, &btc_cfg).await.unwrap();
    assert!(matches!(
        btc_verify,
        NotifyOutcome::Verified(ref v) if v.trade_no == "ORD-BTC-01" && v.callback_no == "inv_btc_1"
    ));

    // A settled invoice's amount is the quote. The re-fetched additional
    // status can report a difference even after InvoiceSettled.
    for (status, reason) in [
        ("PaidOver", Some("btcpay_paid_over")),
        ("PaidPartial", Some("btcpay_paid_partial")),
        (" paidOVER ", Some("btcpay_paid_over")),
        ("None", None),
        ("PaidLate", None),
    ] {
        let base = spawn_mock_http_server(move |_, _| {
            (
                200,
                json!({
                    "id":"inv_btc_1","status":"Settled","additionalStatus":status,
                    "amount":"50.00","currency":"CNY","metadata":{"orderId":"ORD-BTC-01"}
                })
                .to_string(),
            )
        })
        .await;
        let mut cfg = btc_cfg.clone();
        cfg["btcpay_url"] = json!(base);
        let result = btc_gw.verify_notify(&req, &cfg).await.unwrap();
        match (&result, reason) {
            (
                NotifyOutcome::Reconciliation {
                    reason: r,
                    amount_cents: 0,
                    callback_no,
                    trade_no: Some(t),
                    custom_result,
                    ..
                },
                Some(expected),
            ) => {
                assert_eq!(r, expected);
                assert_eq!(callback_no, "inv_btc_1");
                assert_eq!(t, "ORD-BTC-01");
                assert_eq!(custom_result, "success");
            }
            (NotifyOutcome::Verified(v), None) => assert_eq!(v.paid_amount_cents, 5000),
            _ => panic!("{status}: {result:?}"),
        }
    }

    // 2. Coinbase mock server
    let cb_base = spawn_mock_http_server(|_line, _body| {
        (
            200,
            json!({"data": {"hosted_url": "https://commerce.coinbase.com/charges/CB123"}})
                .to_string(),
        )
    })
    .await;
    let cb_gw = reg.resolve("Coinbase").unwrap();
    let cb_cfg = json!({
        "coinbase_url": format!("{cb_base}/charges"),
        "coinbase_api_key": "cb_key",
        "coinbase_webhook_key": "cb_wh_secret"
    });
    let cb_pay = cb_gw
        .pay(&sample_ctx("ORD-CB-01", 4200), &cb_cfg)
        .await
        .unwrap();
    assert_eq!(
        cb_pay.data.as_str().unwrap(),
        "https://commerce.coinbase.com/charges/CB123"
    );
    let cb_body = json!({
        "event": {
            "id": "evt_cb_99",
            "type": "charge:confirmed",
            "data": {
                "id": "charge_cb_1", "code": "CBCODE1",
                "pricing": {"local": {"amount": "42.00", "currency": "CNY"}},
                "metadata": {"outTradeNo": "ORD-CB-01"}
            }
        }
    })
    .to_string();
    let cb_sig = hmac_sha256_hex(b"cb_wh_secret", cb_body.as_bytes()).unwrap();
    let cb_verify = cb_gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("x-cc-webhook-signature".to_string(), cb_sig)]),
                raw_body: cb_body.into_bytes(),
                ..Default::default()
            },
            &cb_cfg,
        )
        .await
        .unwrap();
    assert!(matches!(
        cb_verify,
        NotifyOutcome::Verified(ref v) if v.trade_no == "ORD-CB-01" && v.callback_no == "charge_cb_1"
    ));

    // 3. CoinPayments HMAC-SHA512 IPN
    let cp_gw = reg.resolve("CoinPayments").unwrap();
    let cp_cfg = json!({
        "coinpayments_merchant_id": "MERCHANT_007",
        "coinpayments_ipn_secret": "ipn_secret_512",
        "coinpayments_currency": "USD"
    });
    let cp_pay = cp_gw
        .pay(&sample_ctx("ORD-CP-01", 1500), &cp_cfg)
        .await
        .unwrap();
    assert!(cp_pay.data.as_str().unwrap().contains("coinpayments.net"));

    let cp_params = BTreeMap::from([
        ("amount1".to_string(), "15.00".to_string()),
        ("amount2".to_string(), "0.00050000".to_string()),
        ("currency1".to_string(), "USD".to_string()),
        ("item_number".to_string(), "ORD-CP-01".to_string()),
        ("merchant".to_string(), "MERCHANT_007".to_string()),
        ("received_amount".to_string(), "0.00050000".to_string()),
        ("received_confirms".to_string(), "3".to_string()),
        ("status".to_string(), "100".to_string()),
        ("txn_id".to_string(), "TXN_CP_777".to_string()),
    ]);
    let cp_encoded = encode_form_sorted(&cp_params);
    let cp_hmac = hmac_sha512_hex(b"ipn_secret_512", cp_encoded.as_bytes()).unwrap();
    let cp_verify = cp_gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("hmac".to_string(), cp_hmac)]),
                form: cp_params,
                raw_body: cp_encoded.into_bytes(),
                ..Default::default()
            },
            &cp_cfg,
        )
        .await
        .unwrap();
    assert!(matches!(
        cp_verify,
        NotifyOutcome::Verified(ref v)
            if v.trade_no == "ORD-CP-01"
            && v.callback_no == "TXN_CP_777"
            && v.custom_result.as_deref() == Some("IPN OK")
    ));

    // 4. MGate mock server + MD5 verify
    let mg_base = spawn_mock_http_server(|first_line, body| {
        assert!(first_line.starts_with("POST /v1/gateway/fetch"));
        assert!(body.contains("sign="));
        (
            200,
            json!({"data": {"trade_no": "MG_888", "pay_url": "https://mgate.example.com/pay/MG_888"}})
                .to_string(),
        )
    })
    .await;
    let mg_gw = reg.resolve("MGate").unwrap();
    let mg_cfg = json!({
        "mgate_url": mg_base,
        "mgate_app_id": "app_mg_1",
        "mgate_app_secret": "mg_secret_abc",
        "mgate_source_currency": "CNY"
    });
    let mg_pay = mg_gw
        .pay(&sample_ctx("ORD-MG-01", 2990), &mg_cfg)
        .await
        .unwrap();
    assert_eq!(
        mg_pay.data.as_str().unwrap(),
        "https://mgate.example.com/pay/MG_888"
    );

    let mut mg_cb = BTreeMap::from([
        ("out_trade_no".to_string(), "ORD-MG-01".to_string()),
        ("trade_no".to_string(), "MG_888".to_string()),
        ("total_amount".to_string(), "2990".to_string()),
        // F-06: a terminal success status is now required to settle.
        ("trade_status".to_string(), "TRADE_SUCCESS".to_string()),
        // Audit #7: the callback must carry the currency (config has CNY);
        // a missing/mismatched `source_currency` is rejected. The field is
        // part of the signed payload below.
        ("source_currency".to_string(), "CNY".to_string()),
    ]);
    let mg_sign = md5_hex(format!("{}mg_secret_abc", encode_form_sorted(&mg_cb)).as_bytes());
    mg_cb.insert("sign".to_string(), mg_sign);
    let mg_verify = mg_gw
        .verify_notify(
            &NotifyRequest {
                form: mg_cb,
                ..Default::default()
            },
            &mg_cfg,
        )
        .await
        .unwrap();
    assert!(matches!(
        mg_verify,
        NotifyOutcome::Verified(ref v) if v.trade_no == "ORD-MG-01" && v.callback_no == "MG_888"
    ));

    // Confirm form rendering populates saved config values cleanly
    let form = reg.render_form("MGate", &mg_cfg).unwrap();
    assert_eq!(
        form.get("mgate_app_id").and_then(|f| f.value.as_ref()),
        Some(&Value::String("app_mg_1".to_string()))
    );
}

#[tokio::test]
async fn au_btcpay_coinbase_coinpayments_wrong_currency_still_verifies() {
    // F-AV-2 / F-AV-3: a BTCPay / Coinbase / CoinPayments callback
    // whose currency differs from live config still verifies
    // (AQ-L2 advisory warn, not 400) — the same treatment Stripe
    // got in AR-F2. A revert to hard-400 in any of the three
    // drivers would otherwise pass the suite while re-breaking
    // mid-flight admin currency changes at the webhook; the
    // settlement snapshot check still governs downstream.
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();

    // 1. BTCPay: re-fetched invoice currency USD vs default CNY.
    let btc_base = spawn_mock_http_server(|_first_line, _body| {
        (
            200,
            json!({
                "id": "inv_btc_usd",
                "status": "Settled",
                "amount": "50.00",
                "currency": "USD",
                "metadata": {"orderId": "ORD-BTC-USD"}
            })
            .to_string(),
        )
    })
    .await;
    let btc_gw = reg.resolve("BTCPay").unwrap();
    let btc_cfg = json!({
        "btcpay_url": format!("{btc_base}/"),
        "btcpay_storeId": "store-1",
        "btcpay_api_key": "btc_api_key",
        "btcpay_webhook_key": "btc_wh_secret"
    });
    let btc_body = json!({"invoiceId": "inv_btc_usd", "type": "InvoiceSettled"}).to_string();
    let btc_sig = format!(
        "sha256={}",
        hmac_sha256_hex(b"btc_wh_secret", btc_body.as_bytes()).unwrap()
    );
    match btc_gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("btcpay-sig".to_string(), btc_sig)]),
                raw_body: btc_body.into_bytes(),
                ..Default::default()
            },
            &btc_cfg,
        )
        .await
        .unwrap()
    {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-BTC-USD");
            assert_eq!(v.callback_no, "inv_btc_usd");
            assert_eq!(v.currency.as_deref(), Some("USD"));
        }
        other => panic!("wrong-currency BTCPay callback must still verify: {other:?}"),
    }

    // 2. Coinbase: event pricing currency USD vs default CNY.
    let cb_gw = reg.resolve("Coinbase").unwrap();
    let cb_cfg = json!({
        "coinbase_url": "https://api.commerce.coinbase.com/charges",
        "coinbase_api_key": "cb_key",
        "coinbase_webhook_key": "cb_wh_secret"
    });
    let cb_body = json!({
        "event": {
            "id": "evt_cb_usd",
            "type": "charge:confirmed",
            "data": {
                "pricing": {"local": {"amount": "42.00", "currency": "USD"}},
                "metadata": {"outTradeNo": "ORD-CB-USD"}
            }
        }
    })
    .to_string();
    let cb_sig = hmac_sha256_hex(b"cb_wh_secret", cb_body.as_bytes()).unwrap();
    match cb_gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("x-cc-webhook-signature".to_string(), cb_sig)]),
                raw_body: cb_body.into_bytes(),
                ..Default::default()
            },
            &cb_cfg,
        )
        .await
        .unwrap()
    {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-CB-USD");
            assert_eq!(v.callback_no, "evt_cb_usd");
            assert_eq!(v.currency.as_deref(), Some("USD"));
        }
        other => panic!("wrong-currency Coinbase callback must still verify: {other:?}"),
    }

    // 3. CoinPayments: IPN currency1 EUR vs configured USD.
    let cp_gw = reg.resolve("CoinPayments").unwrap();
    let cp_cfg = json!({
        "coinpayments_merchant_id": "MERCHANT_007",
        "coinpayments_ipn_secret": "ipn_secret_512",
        "coinpayments_currency": "USD"
    });
    let cp_params = BTreeMap::from([
        ("amount1".to_string(), "15.00".to_string()),
        ("amount2".to_string(), "0.00050000".to_string()),
        ("currency1".to_string(), "EUR".to_string()),
        ("item_number".to_string(), "ORD-CP-EUR".to_string()),
        ("merchant".to_string(), "MERCHANT_007".to_string()),
        ("received_amount".to_string(), "0.00050000".to_string()),
        ("received_confirms".to_string(), "3".to_string()),
        ("status".to_string(), "100".to_string()),
        ("txn_id".to_string(), "TXN_CP_EUR".to_string()),
    ]);
    let cp_encoded = encode_form_sorted(&cp_params);
    let cp_hmac = hmac_sha512_hex(b"ipn_secret_512", cp_encoded.as_bytes()).unwrap();
    match cp_gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("hmac".to_string(), cp_hmac)]),
                form: cp_params,
                raw_body: cp_encoded.into_bytes(),
                ..Default::default()
            },
            &cp_cfg,
        )
        .await
        .unwrap()
    {
        NotifyOutcome::Verified(v) => {
            assert_eq!(v.trade_no, "ORD-CP-EUR");
            assert_eq!(v.callback_no, "TXN_CP_EUR");
            assert_eq!(v.currency.as_deref(), Some("EUR"));
        }
        other => panic!("wrong-currency CoinPayments IPN must still verify: {other:?}"),
    }
}

#[tokio::test]
async fn btcpay_invoice_refetch_rejects_non_2xx_before_parsing_json() {
    // R-L3: the invoice re-fetch must check the HTTP status BEFORE parsing
    // JSON — a 500 carrying a Settled-shaped body must never settle.
    let base = spawn_mock_http_server(|_first_line, _body| {
        (
            500,
            json!({
                "id": "inv_btc_500",
                "status": "Settled",
                "amount": "50.00",
                "currency": "CNY",
                "metadata": {"orderId": "ORD-BTC-500"}
            })
            .to_string(),
        )
    })
    .await;
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("BTCPay").unwrap();
    let cfg = json!({
        "btcpay_url": format!("{base}/"),
        "btcpay_storeId": "store-1",
        "btcpay_api_key": "btc_api_key",
        "btcpay_webhook_key": "btc_wh_secret"
    });
    let body = json!({"invoiceId": "inv_btc_500", "type": "InvoiceSettled"}).to_string();
    let sig = format!(
        "sha256={}",
        hmac_sha256_hex(b"btc_wh_secret", body.as_bytes()).unwrap()
    );
    let err = gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("btcpay-sig".to_string(), sig)]),
                raw_body: body.into_bytes(),
                ..Default::default()
            },
            &cfg,
        )
        .await
        .expect_err("a 500 invoice re-fetch must fail, not settle");
    assert!(
        err.to_string().contains("BTCPay invoice fetch failed"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn mgate_pay_maps_gateway_errors_to_a_generic_message() {
    // R-L4: gateway error text goes to the server-side log only; the
    // checkout caller gets one generic message, never the verbatim text.
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("MGate").unwrap();
    for (status, payload) in [
        (
            422u16,
            json!({"errors": {"amount": ["MGATE_INTERNAL_DETAIL_XYZ"]}}),
        ),
        (400u16, json!({"message": "MGATE_SECRET_DETAIL"})),
        (500u16, json!({})),
    ] {
        let base =
            spawn_mock_http_server(move |_first_line, _body| (status, payload.to_string())).await;
        let cfg = json!({
            "mgate_url": base,
            "mgate_app_id": "app_mg_1",
            "mgate_app_secret": "mg_secret_abc",
            "mgate_source_currency": "CNY"
        });
        let err = gw
            .pay(&sample_ctx("ORD-MG-ERR", 2990), &cfg)
            .await
            .expect_err("a non-2xx MGate response must fail");
        let msg = err.to_string();
        assert_eq!(msg, "支付网关请求失败", "unexpected error: {msg}");
        assert!(!msg.contains("MGATE_"), "gateway text leaked: {msg}");
    }
}

#[tokio::test]
async fn security_audit_coinbase_btcpay_and_alipay_rsa_regressions() {
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();

    // C3: Coinbase MUST ignore non-terminal charge:created / charge:pending events
    let cb_gw = reg.resolve("Coinbase").unwrap();
    let cb_cfg = json!({
        "coinbase_url": "https://api.commerce.coinbase.com/charges",
        "coinbase_api_key": "cb_api_key_abc",
        "coinbase_webhook_key": "cb_webhook_secret_xyz"
    });
    for non_terminal in ["charge:created", "charge:pending"] {
        let raw = json!({
            "event": {
                "id": "evt_non_term",
                "type": non_terminal,
                "data": {
                    "metadata": { "out_trade_no": "ORD-CB-SEC-1" },
                    "pricing": { "local": { "amount": "20.00", "currency": "USD" } }
                }
            }
        })
        .to_string()
        .into_bytes();
        let sig = hmac_sha256_hex(b"cb_webhook_secret_xyz", &raw).unwrap();
        let out = cb_gw
            .verify_notify(
                &NotifyRequest {
                    headers: HashMap::from([("x-cc-webhook-signature".to_string(), sig)]),
                    raw_body: raw,
                    ..Default::default()
                },
                &cb_cfg,
            )
            .await
            .unwrap();
        assert!(
            matches!(out, NotifyOutcome::Ignored { .. }),
            "Coinbase event {non_terminal} must never open an order"
        );
    }

    // C4: BTCPay MUST ignore non-settled webhook types and reject non-Settled invoice API status
    let btcpay_processing_base = spawn_mock_http_server(|_first_line, _body| {
        (
            200,
            json!({
                "id": "inv_proc_1",
                "status": "Processing",
                "amount": "20.00",
                "currency": "USD",
                "metadata": {"orderId": "ORD-BTC-SEC-1"}
            })
            .to_string(),
        )
    })
    .await;
    let btc_gw = reg.resolve("BTCPay").unwrap();
    let btc_cfg = json!({
        "btcpay_url": format!("{btcpay_processing_base}/"),
        "btcpay_storeId": "store_123",
        "btcpay_api_key": "btc_key_abc",
        "btcpay_webhook_key": "btc_wh_secret"
    });

    // Webhook type InvoiceCreated -> Ignored without opening order
    let created_body = json!({"type": "InvoiceCreated", "invoiceId": "inv_proc_1"})
        .to_string()
        .into_bytes();
    let created_sig = format!(
        "sha256={}",
        hmac_sha256_hex(b"btc_wh_secret", &created_body).unwrap()
    );
    let created_out = btc_gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("btcpay-sig".to_string(), created_sig)]),
                raw_body: created_body,
                ..Default::default()
            },
            &btc_cfg,
        )
        .await
        .unwrap();
    assert!(matches!(created_out, NotifyOutcome::Ignored { .. }));

    // Webhook type InvoiceSettled when API says status="Processing" -> Error (rejected)
    let settled_body = json!({"type": "InvoiceSettled", "invoiceId": "inv_proc_1"})
        .to_string()
        .into_bytes();
    let settled_sig = format!(
        "sha256={}",
        hmac_sha256_hex(b"btc_wh_secret", &settled_body).unwrap()
    );
    let settled_err = btc_gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("btcpay-sig".to_string(), settled_sig)]),
                raw_body: settled_body,
                ..Default::default()
            },
            &btc_cfg,
        )
        .await;
    assert!(
        settled_err.is_err(),
        "BTCPay invoice in Processing status must be rejected"
    );

    // H7: Alipay SHA-1 RSA must be rejected in sign_rsa, verify_rsa, and verify_notify
    let priv_key = PrivateKey::generate();
    let pub_key = priv_key.to_public_key();
    assert!(
        AlipayF2fGateway::sign_rsa(&priv_key, "RSA", "out_trade_no=1").is_err(),
        "SHA-1 RSA signing must be forbidden"
    );
    let valid_rsa2_sig = AlipayF2fGateway::sign_rsa(&priv_key, "RSA2", "out_trade_no=1").unwrap();
    assert!(
        !AlipayF2fGateway::verify_rsa(&pub_key, "RSA", "out_trade_no=1", &valid_rsa2_sig),
        "SHA-1 RSA verification must be forbidden"
    );

    let priv_pem = priv_key.to_pkcs8_pem(LineEnding::LF).unwrap();
    let pub_pem = pub_key.to_public_key_pem(LineEnding::LF).unwrap();
    let ali_gw = reg.resolve("AlipayF2F").unwrap();
    let ali_cfg = json!({
        "app_id": "202600001",
        "private_key": priv_pem.as_str(),
        "public_key": pub_pem.as_str()
    });
    let mut ali_form = BTreeMap::from([
        ("app_id".to_string(), "202600001".to_string()),
        ("out_trade_no".to_string(), "ORD-ALI-SEC-1".to_string()),
        ("trade_no".to_string(), "ALI_CB_SEC_1".to_string()),
        ("trade_status".to_string(), "TRADE_SUCCESS".to_string()),
        ("total_amount".to_string(), "19.90".to_string()),
    ]);
    let ali_sig =
        AlipayF2fGateway::sign_rsa(&priv_key, "RSA2", &join_raw_sorted(&ali_form)).unwrap();
    ali_form.insert("sign".to_string(), ali_sig);
    ali_form.insert("sign_type".to_string(), "RSA".to_string()); // Downgrade attack!

    assert!(
        ali_gw
            .verify_notify(
                &NotifyRequest {
                    form: ali_form,
                    ..Default::default()
                },
                &ali_cfg,
            )
            .await
            .is_err(),
        "Alipay downgrade sign_type=RSA must be rejected"
    );
}

// =============================================================================
// WS1b payment fixes (2026-12-06)
// =============================================================================

/// Builds a signed MGate callback form (MD5 over sorted params + secret).
/// `status` is `Some(field, value)` to include a status field, `None` to omit it.
fn mgate_signed_callback(
    status: Option<(&str, &str)>,
    total_amount: &str,
) -> (BTreeMap<String, String>, Value) {
    let mut params = BTreeMap::from([
        ("out_trade_no".to_string(), "ORD-MG-01".to_string()),
        ("trade_no".to_string(), "MG_888".to_string()),
        ("total_amount".to_string(), total_amount.to_string()),
        // P-2: callbacks must declare their currency (CNY here).
        ("source_currency".to_string(), "CNY".to_string()),
    ]);
    if let Some((field, value)) = status {
        params.insert(field.to_string(), value.to_string());
    }
    let sign = md5_hex(format!("{}mg_secret_abc", encode_form_sorted(&params)).as_bytes());
    params.insert("sign".to_string(), sign);
    let cfg = json!({
        "mgate_url": "https://mgate.example.com",
        "mgate_app_id": "app_mg_1",
        "mgate_app_secret": "mg_secret_abc",
        "mgate_source_currency": "CNY"
    });
    (params, cfg)
}

#[tokio::test]
async fn ws1b_mgate_requires_terminal_success_status() {
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("MGate").unwrap();

    // F-06: TRADE_SUCCESS settles (integer cents, as pay() sends).
    let (form, cfg) = mgate_signed_callback(Some(("trade_status", "TRADE_SUCCESS")), "2990");
    let ok = gw
        .verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .unwrap();
    assert!(matches!(
        ok,
        NotifyOutcome::Verified(ref v) if v.trade_no == "ORD-MG-01" && v.paid_amount_cents == 2990
    ));

    // F-06: no status field at all -> fail closed (reject), even with valid MD5.
    // UNVERIFIED live: if the real MGate callback carries no status field,
    // this rejects every callback until the allowlist is corrected from a
    // real sandbox callback.
    let (form, cfg) = mgate_signed_callback(None, "2990");
    assert!(
        gw.verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg
        )
        .await
        .is_err(),
        "MGate callback without any status field must fail closed"
    );

    // F-06: recognised non-success status (pending) -> Ignored, never Verified.
    let (form, cfg) = mgate_signed_callback(Some(("trade_status", "WAIT_BUYER_PAY")), "2990");
    let ignored = gw
        .verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .unwrap();
    assert!(
        matches!(ignored, NotifyOutcome::Ignored { .. }),
        "pending MGate callback must be Ignored, got {ignored:?}"
    );

    // F-06: recognised terminal failure -> Ignored, never Verified.
    let (form, cfg) = mgate_signed_callback(Some(("trade_status", "TRADE_CLOSED")), "2990");
    let ignored = gw
        .verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .unwrap();
    assert!(matches!(ignored, NotifyOutcome::Ignored { .. }));

    // F-06: unknown status value -> fail closed (reject).
    let (form, cfg) = mgate_signed_callback(Some(("trade_status", "SOMETHING_NEW")), "2990");
    assert!(
        gw.verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg
        )
        .await
        .is_err(),
        "MGate callback with unknown status value must fail closed"
    );

    // F-06: alternate field name `pay_status` + alternate success value.
    let (form, cfg) = mgate_signed_callback(Some(("pay_status", "SUCCESS")), "2990");
    let ok = gw
        .verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .unwrap();
    assert!(matches!(ok, NotifyOutcome::Verified(_)));

    // B-L-15: decimal total_amount is read as major units ("29.90" -> 2990).
    let (form, cfg) = mgate_signed_callback(Some(("trade_status", "TRADE_SUCCESS")), "29.90");
    let ok = gw
        .verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .unwrap();
    assert!(matches!(
        ok,
        NotifyOutcome::Verified(ref v) if v.paid_amount_cents == 2990
    ));
}

/// Builds a signed CoinPayments IPN form (HMAC-SHA512 over sorted params).
fn coinpayments_signed_ipn(
    status: &str,
    amount1: &str,
    amount2: Option<&str>,
    received_amount: Option<&str>,
) -> (BTreeMap<String, String>, Value) {
    let mut params = BTreeMap::from([
        ("amount1".to_string(), amount1.to_string()),
        ("currency1".to_string(), "USD".to_string()),
        ("item_number".to_string(), "ORD-CP-01".to_string()),
        ("merchant".to_string(), "MERCHANT_007".to_string()),
        ("status".to_string(), status.to_string()),
        ("txn_id".to_string(), "TXN_CP_777".to_string()),
    ]);
    if let Some(a2) = amount2 {
        params.insert("amount2".to_string(), a2.to_string());
    }
    if let Some(r) = received_amount {
        params.insert("received_amount".to_string(), r.to_string());
    }
    let cfg = json!({
        "coinpayments_merchant_id": "MERCHANT_007",
        "coinpayments_ipn_secret": "ipn_secret_512",
        "coinpayments_currency": "USD"
    });
    // The HMAC header is computed by `coinpayments_ipn_request` from the params.
    (params, cfg)
}

fn coinpayments_ipn_request(params: BTreeMap<String, String>) -> NotifyRequest {
    let encoded = encode_form_sorted(&params);
    let hmac = hmac_sha512_hex(b"ipn_secret_512", encoded.as_bytes()).unwrap();
    NotifyRequest {
        headers: HashMap::from([("hmac".to_string(), hmac)]),
        form: params,
        raw_body: encoded.into_bytes(),
        ..Default::default()
    }
}

#[tokio::test]
async fn ws1b_coinpayments_requires_received_amount() {
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("CoinPayments").unwrap();

    // B-L-14: full receipt at status 100 settles (received == amount2).
    let (params, cfg) =
        coinpayments_signed_ipn("100", "15.00", Some("0.00050000"), Some("0.00050000"));
    let ok = gw
        .verify_notify(&coinpayments_ipn_request(params), &cfg)
        .await
        .unwrap();
    assert!(matches!(
        ok,
        NotifyOutcome::Verified(ref v) if v.paid_amount_cents == 1500
    ));

    // B-L-14: status == 2 (gateway-documented ship condition) with full
    // receipt settles — the status check itself is intentionally unchanged.
    let (params, cfg) =
        coinpayments_signed_ipn("2", "15.00", Some("0.00050000"), Some("0.00050000"));
    let ok = gw
        .verify_notify(&coinpayments_ipn_request(params), &cfg)
        .await
        .unwrap();
    assert!(matches!(ok, NotifyOutcome::Verified(_)));

    for status in ["2", "100"] {
        for (expected, received) in [
            ("0.00050000", "0.00060000"),
            ("0.00050000", "0.00025000"),
            ("0.00050000", "0.00010000"),
            ("0.00050000", "0"),
            ("0.00050000", "0.00050000000000000001"),
            ("0", "0.00"),
            ("0", "1"),
        ] {
            let (params, cfg) =
                coinpayments_signed_ipn(status, "15.00", Some(expected), Some(received));
            let result = gw
                .verify_notify(&coinpayments_ipn_request(params), &cfg)
                .await;
            assert!(
                matches!(&result, Ok(NotifyOutcome::Reconciliation {
                reason, amount_cents: 0, trade_no: Some(t), callback_no, custom_result, ..
            }) if reason == "coin_amount_mismatch" && t == "ORD-CP-01"
                && callback_no == "TXN_CP_777" && custom_result == "IPN OK"),
                "{status} {expected} vs {received}: {result:?}"
            );
        }
    }
    for (a, b) in [
        ("0.0005", "+00.000500"),
        ("00010.0", "10"),
        ("0.00000000000000000001", "0.000000000000000000010"),
    ] {
        let (params, cfg) = coinpayments_signed_ipn("100", "15.000", Some(a), Some(b));
        assert!(
            matches!(gw.verify_notify(&coinpayments_ipn_request(params), &cfg).await,
            Ok(NotifyOutcome::Verified(v)) if v.paid_amount_cents == 1500)
        );
    }
    for invalid in ["", "-1", "1.0.0", ".", "1e-8", "NaN"] {
        let (params, cfg) = coinpayments_signed_ipn("100", "15.00", Some(invalid), Some(invalid));
        assert!(
            gw.verify_notify(&coinpayments_ipn_request(params), &cfg)
                .await
                .is_err()
        );
    }

    // B-L-14: missing received_amount fails closed.
    let (params, cfg) = coinpayments_signed_ipn("100", "15.00", Some("0.00050000"), None);
    assert!(
        gw.verify_notify(&coinpayments_ipn_request(params), &cfg)
            .await
            .is_err(),
        "CoinPayments IPN without received_amount must fail closed"
    );

    // B-L-14: missing amount2 fails closed (nothing to compare receipt against).
    let (params, cfg) = coinpayments_signed_ipn("100", "15.00", None, Some("0.00050000"));
    assert!(
        gw.verify_notify(&coinpayments_ipn_request(params), &cfg)
            .await
            .is_err(),
        "CoinPayments IPN without amount2 must fail closed"
    );

    // T4/P1-1: unsigned query must not supply missing received_amount.
    let (params, cfg) = coinpayments_signed_ipn("100", "15.00", Some("0.00050000"), None);
    let mut req = coinpayments_ipn_request(params);
    req.query
        .insert("received_amount".to_string(), "999".to_string());
    assert!(
        gw.verify_notify(&req, &cfg).await.is_err(),
        "query-injected received_amount must not settle"
    );
    // Duplicate form field in signed body is rejected.
    let (params, cfg) =
        coinpayments_signed_ipn("100", "15.00", Some("0.00050000"), Some("0.00050000"));
    let mut req = coinpayments_ipn_request(params);
    let dup = format!(
        "{}&status=100",
        String::from_utf8(req.raw_body.clone()).unwrap()
    );
    req.headers.insert(
        "hmac".to_string(),
        hmac_sha512_hex(b"ipn_secret_512", dup.as_bytes()).unwrap(),
    );
    req.raw_body = dup.into_bytes();
    assert!(
        gw.verify_notify(&req, &cfg).await.is_err(),
        "duplicate IPN field must be rejected"
    );

    // Pending status (0) is still Ignored, unchanged.
    let (params, cfg) =
        coinpayments_signed_ipn("0", "15.00", Some("0.00050000"), Some("0.00010000"));
    let pending = gw
        .verify_notify(&coinpayments_ipn_request(params), &cfg)
        .await
        .unwrap();
    assert!(matches!(pending, NotifyOutcome::Ignored { .. }));
}

#[tokio::test]
async fn ws1b_stripe_webhook_tolerance_cannot_be_disabled() {
    use xboard_core::payments::stripe::{StripeGateway, resolve_webhook_tolerance_secs};

    // L-7: resolver clamps — absent/<=0 fall back to 300, tiny values floor at 60.
    assert_eq!(resolve_webhook_tolerance_secs(None), 300);
    assert_eq!(resolve_webhook_tolerance_secs(Some(0)), 300);
    assert_eq!(resolve_webhook_tolerance_secs(Some(-5)), 300);
    assert_eq!(resolve_webhook_tolerance_secs(Some(5)), 60);
    assert_eq!(resolve_webhook_tolerance_secs(Some(60)), 60);
    assert_eq!(resolve_webhook_tolerance_secs(Some(300)), 300);
    assert_eq!(resolve_webhook_tolerance_secs(Some(3600)), 3600);
    // Audit pass 1 L2 / pass 3 P-6: above one hour clamps to 3600 s.
    assert_eq!(resolve_webhook_tolerance_secs(Some(86400)), 3600);
    assert_eq!(resolve_webhook_tolerance_secs(Some(i64::MAX)), 3600);

    // L-7: a webhook timestamped 1000 s ago must be rejected even when the
    // channel config sets webhook_tolerance_secs = 0 (previously: check
    // silently disabled, replay accepted).
    let secret = "whsec_test_tolerance";
    let payload = br#"{"id":"evt_old","type":"payment_intent.succeeded","data":{"object":{"id":"pi_old","amount_received":1000,"currency":"cny","metadata":{"out_trade_no":"ORD-ST-OLD"}}}}"#;
    let old_ts = Utc::now().timestamp() - 1000;
    let signed = format!("{old_ts}.{}", String::from_utf8_lossy(payload));
    let sig = hmac_sha256_hex(secret.as_bytes(), signed.as_bytes()).unwrap();
    let header = format!("t={old_ts},v1={sig}");
    let cfg_zero = json!({
        "stripe_webhook_key": secret,
        "currency": "cny",
        "webhook_tolerance_secs": 0
    });
    let gw = StripeGateway::with_ssrf(reqwest::Client::builder().build().unwrap(), false);
    let err = gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("stripe-signature".to_string(), header.clone())]),
                raw_body: payload.to_vec(),
                ..Default::default()
            },
            &cfg_zero,
        )
        .await;
    assert!(
        err.is_err(),
        "stale Stripe webhook must be rejected with tolerance 0"
    );

    // Same stale webhook with an explicit 3600 s tolerance is accepted.
    let cfg_wide = json!({
        "stripe_webhook_key": secret,
        "currency": "cny",
        "webhook_tolerance_secs": 3600
    });
    let ok = gw
        .verify_notify(
            &NotifyRequest {
                headers: HashMap::from([("stripe-signature".to_string(), header)]),
                raw_body: payload.to_vec(),
                ..Default::default()
            },
            &cfg_wide,
        )
        .await
        .unwrap();
    assert!(matches!(ok, NotifyOutcome::Verified(_)));
}

#[test]
fn ws1b_expected_currency_per_driver() {
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();

    // Fixed-currency gateways.
    assert_eq!(
        reg.resolve("EPay").unwrap().expected_currency(&json!({})),
        Some("CNY".to_string())
    );
    assert_eq!(
        reg.resolve("AlipayF2F")
            .unwrap()
            .expected_currency(&json!({})),
        Some("CNY".to_string())
    );
    // Config-currency gateways default to CNY and normalise case.
    assert_eq!(
        reg.resolve("StripeCheckout")
            .unwrap()
            .expected_currency(&json!({})),
        Some("CNY".to_string())
    );
    assert_eq!(
        reg.resolve("StripeCheckout")
            .unwrap()
            .expected_currency(&json!({"currency": "usd"})),
        Some("USD".to_string())
    );
    assert_eq!(
        reg.resolve("BTCPay")
            .unwrap()
            .expected_currency(&json!({"currency": "EUR"})),
        Some("EUR".to_string())
    );
    assert_eq!(
        reg.resolve("Coinbase")
            .unwrap()
            .expected_currency(&json!({"currency": "hkd"})),
        Some("HKD".to_string())
    );
    // CoinPayments reads its own key; missing key declares nothing.
    assert_eq!(
        reg.resolve("CoinPayments")
            .unwrap()
            .expected_currency(&json!({"coinpayments_currency": "USD"})),
        Some("USD".to_string())
    );
    assert_eq!(
        reg.resolve("CoinPayments")
            .unwrap()
            .expected_currency(&json!({})),
        None
    );
    // MGate reads its optional source currency; unset declares nothing.
    assert_eq!(
        reg.resolve("MGate")
            .unwrap()
            .expected_currency(&json!({"mgate_source_currency": "cny"})),
        Some("CNY".to_string())
    );
    // P-2: MGate now defaults to CNY when unconfigured, like the other
    // gateways — no more all-layers-open currency hole.
    assert_eq!(
        reg.resolve("MGate").unwrap().expected_currency(&json!({})),
        Some("CNY".to_string())
    );
}

#[tokio::test]
async fn ws1b_mgate_callback_currency_is_mandatory() {
    let reg = PaymentGatewayRegistry::with_default_client().unwrap();
    let gw = reg.resolve("MGate").unwrap();

    // Missing source_currency -> rejected even with valid MD5 + success status.
    let (mut form, cfg) = mgate_signed_callback(Some(("trade_status", "TRADE_SUCCESS")), "2990");
    form.remove("source_currency");
    form.remove("sign");
    // Re-sign without the currency field (signature covers the params).
    let sign = md5_hex(format!("{}mg_secret_abc", encode_form_sorted(&form)).as_bytes());
    form.insert("sign".to_string(), sign);
    assert!(
        gw.verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg
        )
        .await
        .is_err(),
        "MGate callback without source_currency must fail closed"
    );

    // Wrong currency -> rejected.
    let (mut form, cfg) = mgate_signed_callback(Some(("trade_status", "TRADE_SUCCESS")), "2990");
    form.insert("source_currency".to_string(), "USD".to_string());
    form.remove("sign");
    let sign = md5_hex(format!("{}mg_secret_abc", encode_form_sorted(&form)).as_bytes());
    form.insert("sign".to_string(), sign);
    assert!(
        gw.verify_notify(
            &NotifyRequest {
                form,
                ..Default::default()
            },
            &cfg
        )
        .await
        .is_err(),
        "MGate callback with mismatched currency must fail closed"
    );
}

#[test]
fn ws1b_currency_matches_logic() {
    use xboard_core::services::order::currency_matches;
    assert!(currency_matches(Some("CNY"), Some("cny")));
    assert!(currency_matches(Some(" USD "), Some("usd")));
    assert!(!currency_matches(Some("CNY"), Some("USD")));
    assert!(!currency_matches(Some("USD"), Some("CNY")));
    // Missing currency on either side cannot fail the check.
    assert!(currency_matches(None, Some("USD")));
    assert!(currency_matches(Some("CNY"), None));
    assert!(currency_matches(None, None));
}
