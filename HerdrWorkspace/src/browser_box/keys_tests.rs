use super::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use tokio::net::TcpListener;

fn base32_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let mut buffer: u32 = 0;
    let mut bits_left: u8 = 0;
    for &b in bytes {
        buffer = (buffer << 8) | u32::from(b);
        bits_left += 8;
        while bits_left >= 5 {
            bits_left -= 5;
            let idx = ((buffer >> bits_left) & 0x1f) as usize;
            out.push(ALPHABET[idx] as char);
        }
    }
    if bits_left > 0 {
        let idx = ((buffer << (5 - bits_left)) & 0x1f) as usize;
        out.push(ALPHABET[idx] as char);
    }
    out
}

#[test]
fn rfc6238_official_test_vectors() {
    // Official RFC 6238 Appendix B seeds:
    let seed_sha1 = base32_encode(b"12345678901234567890");
    let seed_sha256 = base32_encode(b"12345678901234567890123456789012");
    let seed_sha512 =
        base32_encode(b"1234567890123456789012345678901234567890123456789012345678901234");

    let cases = [
        (59u64, "94287082", "46119246", "90693936", 1u64),
        (1111111109, "07081804", "68084774", "25091201", 1),
        (1111111111, "14050471", "67062674", "99943326", 29),
        (1234567890, "89005924", "91819424", "93441116", 30),
        (2000000000, "69279037", "90698825", "38618901", 10),
        (20000000000, "65353130", "77737706", "47863826", 10),
    ];

    for (ts, exp1, exp256, exp512, rem) in cases {
        let c1 = totp_code_at(&seed_sha1, 8, 30, TotpAlgorithm::Sha1, ts).unwrap();
        assert_eq!(c1.code, exp1, "SHA1 at {ts}");
        assert_eq!(c1.seconds_remaining, rem);
        let c256 = totp_code_at(&seed_sha256, 8, 30, TotpAlgorithm::Sha256, ts).unwrap();
        assert_eq!(c256.code, exp256, "SHA256 at {ts}");
        let c512 = totp_code_at(&seed_sha512, 8, 30, TotpAlgorithm::Sha512, ts).unwrap();
        assert_eq!(c512.code, exp512, "SHA512 at {ts}");
    }

    // Standard 6-digit truncation matches last 6 digits of 8-digit code.
    let six = totp_code_at(&seed_sha1, 6, 30, TotpAlgorithm::Sha1, 59).unwrap();
    assert_eq!(six.code, "287082");
    assert_eq!(six.digits, 6);
    assert_eq!(six.period, 30);
    assert_eq!(six.seconds_remaining, 1);
}

#[test]
fn base32_rejects_invalid_and_normalizes_valid() {
    assert_eq!(
        normalize_base32("jbsw-y3dp ehpk 3pxp====").unwrap(),
        "JBSWY3DPEHPK3PXP"
    );
    assert_eq!(base32_decode("JBSWY3DPEHPK3PXP").unwrap(), b"Hello!\xde\xad\xbe\xef");

    for bad in ["", "   ", "12345678", "ABC=DEF=", "A", "ABC", "ABCDEF", "JBSW!3DP"] {
        assert!(base32_decode(bad).is_err(), "expected error for {bad:?}");
    }
}

#[test]
fn otpauth_uri_parsing_handles_variants_and_never_leaks_secret_in_errors() {
    let parsed = parse_otpauth_totp(
        "otpauth://totp/GitHub:alice%40example.com?secret=jbswy3dp-ehpk3pxp&issuer=GitHub&algorithm=SHA256&digits=8&period=60",
    )
    .unwrap();
    assert_eq!(parsed.issuer, "GitHub");
    assert_eq!(parsed.account, "alice@example.com");
    assert_eq!(parsed.secret, "JBSWY3DPEHPK3PXP");
    assert_eq!(parsed.algorithm, TotpAlgorithm::Sha256);
    assert_eq!(parsed.digits, 8);
    assert_eq!(parsed.period, 60);

    // Label prefix acts as issuer when query issuer is omitted.
    let from_label = parse_otpauth_totp("otpauth://totp/Stripe:ops@acme.io?secret=JBSWY3DPEHPK3PXP").unwrap();
    assert_eq!(from_label.issuer, "Stripe");
    assert_eq!(from_label.account, "ops@acme.io");
    assert_eq!(from_label.algorithm, TotpAlgorithm::Sha1);
    assert_eq!(from_label.digits, 6);
    assert_eq!(from_label.period, 30);

    // HOTP is refused.
    assert!(parse_otpauth_totp("otpauth://hotp/Test:u?secret=JBSWY3DPEHPK3PXP&counter=1").is_err());

    // Invalid parameters never echo the secret back.
    let secret = "SUPERSECRETBASE32";
    let err = parse_otpauth_totp(&format!(
        "otpauth://totp/Bad?secret={secret}&digits=7"
    ))
    .unwrap_err();
    assert!(!err.contains(secret), "{err}");

    let err2 = parse_otpauth_totp(&format!(
        "otpauth://totp/Bad?secret={secret}111"
    ))
    .unwrap_err();
    assert!(!err2.contains(secret), "{err2}");
}

#[test]
fn store_crud_permissions_redaction_and_bot_removal_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();

    let pk = StoredPasskey {
        id: "AbCd+Ef/Gg==".into(),
        rp_id: "github.com".into(),
        user_handle: Some("dXNlcg==".into()),
        user_name: Some("konrad".into()),
        private_key: "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgSECRETKEYDATA".into(),
        is_resident_key: true,
        sign_count: 1,
        created_at_ms: 1_700_000_000_000,
        last_used_at_ms: None,
    };
    assert!(upsert_passkey(data, "ana", pk.clone()).unwrap());
    // Duplicate upsert does not duplicate entry.
    assert!(!upsert_passkey(data, "ana", pk.clone()).unwrap());

    assert!(record_passkey_assertion(data, "ana", "AbCd+Ef/Gg==", Some(5)).unwrap());

    let totp = add_totp(
        data,
        "ana",
        TotpDraft {
            issuer: "GitHub".into(),
            account: "konrad".into(),
            secret: "JBSWY3DPEHPK3PXP".into(),
            digits: 6,
            period: 30,
            algorithm: TotpAlgorithm::Sha1,
        },
    )
    .unwrap();

    // Permissions on directory (0700) and file (0600).
    let dir_mode = fs::metadata(data.join(DIR)).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    let file_mode = fs::metadata(file_path(data, "ana").unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);

    // Public views NEVER contain privateKey or TOTP secret.
    let views = list_views(data, "ana").unwrap();
    assert_eq!(views.passkeys.len(), 1);
    assert_eq!(views.passkeys[0].sign_count, 5);
    assert!(views.passkeys[0].last_used_at_ms.is_some());
    assert_eq!(views.totp.len(), 1);
    let views_json = serde_json::to_string(&views).unwrap();
    assert!(!views_json.contains("SECRETKEYDATA"), "{views_json}");
    assert!(!views_json.contains("JBSWY3DPEHPK3PXP"), "{views_json}");
    assert!(!views_json.contains("privateKey"), "{views_json}");
    assert!(!views_json.contains("secret"), "{views_json}");

    // Code view NEVER contains secret.
    let code = get_totp_code(data, "ana", &totp.id).unwrap().unwrap();
    assert_eq!(code.code.len(), 6);
    assert!((1..=30).contains(&code.seconds_remaining));
    let code_json = serde_json::to_string(&code).unwrap();
    assert!(!code_json.contains("JBSWY3DPEHPK3PXP"), "{code_json}");

    // Debug impls redact secrets.
    assert!(!format!("{pk:?}").contains("SECRETKEYDATA"));
    let loaded = load(data, "ana");
    assert!(!format!("{:?}", loaded.totp[0]).contains("JBSWY3DPEHPK3PXP"));

    // Sensitive strings integrate with secrets::redact.
    let sens = sensitive_strings(data, "ana");
    assert!(sens.contains(&pk.private_key));
    assert!(sens.contains(&"JBSWY3DPEHPK3PXP".to_string()));
    let leaked_line = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {"content": [{"type": "text", "text": format!("pk={} totp={}", pk.private_key, "JBSWY3DPEHPK3PXP")}]}
    }))
    .unwrap();
    let crate::browser_box::secrets::Redacted::Masked(masked) =
        crate::browser_box::secrets::redact(&leaked_line, &sens)
    else {
        panic!("expected redaction");
    };
    let masked_str = String::from_utf8(masked).unwrap();
    assert!(!masked_str.contains("SECRETKEYDATA"), "{masked_str}");
    assert!(!masked_str.contains("JBSWY3DPEHPK3PXP"), "{masked_str}");

    // Delete passkey using URL-safe base64 variant works too!
    let url_safe_id = "AbCd-Ef_Gg";
    assert_eq!(
        delete_passkey(data, "ana", url_safe_id).unwrap().as_deref(),
        Some("AbCd+Ef/Gg==")
    );
    assert!(list_views(data, "ana").unwrap().passkeys.is_empty());

    // Delete TOTP.
    assert!(delete_totp(data, "ana", &totp.id).unwrap());
    assert!(list_views(data, "ana").unwrap().totp.is_empty());

    // Add again and verify bot-removal cleanup removes the file.
    assert!(upsert_passkey(data, "ana", pk).unwrap());
    assert!(file_path(data, "ana").unwrap().exists());
    forget(data, "ana");
    assert!(!file_path(data, "ana").unwrap().exists());
}

#[test]
fn cdp_coordinator_lifecycle_replay_cross_tab_sync_and_removal() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();

    // Seed an existing persisted passkey before Chrome connects.
    let existing = StoredPasskey {
        id: "cred-existing".into(),
        rp_id: "stripe.com".into(),
        user_handle: Some("dXNlcg==".into()),
        user_name: Some("ops@acme.io".into()),
        private_key: "EXISTING_PKCS8_KEY".into(),
        is_resident_key: true,
        sign_count: 3,
        created_at_ms: 1_000,
        last_used_at_ms: None,
    };
    upsert_passkey(data, "ana", existing).unwrap();

    let mut coord = WebAuthnCoordinator::new(data.to_path_buf(), "ana".into());
    let init = coord.on_connected();
    assert_eq!(init.len(), 1);
    assert_eq!(init[0]["method"], "Target.setAutoAttach");
    assert_eq!(init[0]["params"]["flatten"], true);

    // Non-extension website service workers are immediately detached so they are not leaked;
    // devtools:// pages are ignored.
    let sw_out = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "sw1", "targetInfo": {"targetId": "T0", "type": "service_worker", "url": "https://stripe.com/sw.js"}}
    }));
    assert_eq!(sw_out.len(), 1);
    assert_eq!(sw_out[0]["method"], "Target.detachFromTarget");
    assert_eq!(sw_out[0]["params"]["sessionId"], "sw1");
    assert!(coord
        .on_cdp_message(&json!({
            "method": "Target.attachedToTarget",
            "params": {"sessionId": "dt1", "targetInfo": {"targetId": "T0b", "type": "page", "url": "devtools://devtools/bundled/inspector.html"}}
        }))
        .is_empty());

    // Page tab 1 attaches -> WebAuthn.enable + WebAuthn.addVirtualAuthenticator.
    let msgs = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://stripe.com/login"}}
    }));
    assert_eq!(msgs.len(), 5);
    assert_eq!(msgs[0]["method"], "WebAuthn.enable");
    assert_eq!(msgs[0]["params"]["enableUI"], false);
    assert_eq!(msgs[0]["sessionId"], "S1");
    assert_eq!(msgs[1]["method"], "WebAuthn.addVirtualAuthenticator");
    let platform_options = json!({
        "protocol": "ctap2",
        "ctap2Version": "ctap2_1",
        "transport": "internal",
        "hasResidentKey": true,
        "hasUserVerification": true,
        "isUserVerified": true,
        "automaticPresenceSimulation": true
    });
    assert_eq!(msgs[1]["params"]["options"], platform_options);
    let add_auth_id = msgs[1]["id"].as_u64().unwrap();

    // Virtual authenticator created -> replays existing persisted credential.
    let replay = coord.on_cdp_message(&json!({
        "id": add_auth_id,
        "result": {"authenticatorId": "auth-1"}
    }));
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0]["method"], "WebAuthn.addCredential");
    assert_eq!(replay[0]["sessionId"], "S1");
    assert_eq!(replay[0]["params"]["authenticatorId"], "auth-1");
    assert_eq!(
        replay[0]["params"]["credential"],
        json!({
            "credentialId": "cred-existing",
            "rpId": "stripe.com",
            "isResidentCredential": true,
            "privateKey": "EXISTING_PKCS8_KEY",
            "userHandle": "dXNlcg==",
            "userName": "ops@acme.io",
            "signCount": 3
        })
    );

    // Tab 2 attaches too, testing fallback when ctap2Version is rejected.
    let msgs2 = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S2", "targetInfo": {"targetId": "T2", "type": "page", "url": "https://github.com/login"}}
    }));
    let add_auth_2_id = msgs2[1]["id"].as_u64().unwrap();
    let retry = coord.on_cdp_message(&json!({
        "id": add_auth_2_id,
        "error": {"code": -32602, "message": "Invalid ctap2Version"}
    }));
    assert_eq!(retry.len(), 1);
    let mut fallback_options = platform_options;
    fallback_options.as_object_mut().unwrap().remove("ctap2Version");
    assert_eq!(retry[0]["params"]["options"], fallback_options);
    let retry_id = retry[0]["id"].as_u64().unwrap();
    let replay2 = coord.on_cdp_message(&json!({
        "id": retry_id,
        "result": {"authenticatorId": "auth-2"}
    }));
    assert_eq!(replay2.len(), 1);
    assert_eq!(replay2[0]["params"]["credential"], replay[0]["params"]["credential"]);

    // Site creates a brand new passkey in Tab 1 -> persisted & synced to Tab 2!
    let sync = coord.on_cdp_message(&json!({
        "method": "WebAuthn.credentialAdded",
        "sessionId": "S1",
        "params": {
            "authenticatorId": "auth-1",
            "credential": {
                "credentialId": "cred-new-gh",
                "isResidentCredential": true,
                "rpId": "github.com",
                "privateKey": "NEW_GITHUB_PKCS8_KEY",
                "userHandle": "Z2g=",
                "userName": "alice",
                "signCount": 1
            }
        }
    }));
    assert_eq!(sync.len(), 1);
    assert_eq!(sync[0]["method"], "WebAuthn.addCredential");
    assert_eq!(sync[0]["sessionId"], "S2");
    assert_eq!(sync[0]["params"]["authenticatorId"], "auth-2");
    assert_eq!(sync[0]["params"]["credential"]["credentialId"], "cred-new-gh");

    // Verify persisted to disk with 0600 permissions.
    let stored = load(data, "ana");
    assert_eq!(stored.passkeys.len(), 2);
    assert_eq!(stored.passkeys[1].rp_id, "github.com");

    // Credential asserted -> signCount & lastUsedAtMs updated.
    coord.on_cdp_message(&json!({
        "method": "WebAuthn.credentialAsserted",
        "sessionId": "S2",
        "params": {
            "authenticatorId": "auth-2",
            "credential": {"credentialId": "cred-new-gh", "signCount": 9}
        }
    }));
    let updated = load(data, "ana");
    assert_eq!(updated.passkeys[1].sign_count, 9);
    assert!(updated.passkeys[1].last_used_at_ms.is_some());

    // Live removal sends WebAuthn.removeCredential to both S1 and S2.
    let rem = coord.on_command(CoordinatorCmd::RemovePasskey {
        credential_id: "cred-new-gh".into(),
    });
    assert_eq!(rem.len(), 2);
    assert!(rem.iter().all(|m| m["method"] == "WebAuthn.removeCredential"));
}

#[tokio::test]
async fn live_websocket_cdp_attaches_and_persists_new_passkeys() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let persisted = Arc::new(tokio::sync::Notify::new());
    let persisted_rx = persisted.clone();

    // Minimal HTTP + WebSocket mock Chrome CDP server.
    tokio::spawn(async move {
        // 1) GET /json/version
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
        let body = json!({"webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/test")}).to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, resp.as_bytes()).await;
        drop(stream);

        // 2) WebSocket /devtools/browser/test
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(WsMessage::Text(text))) = ws.next().await {
            let msg: Value = serde_json::from_str(text.as_ref()).unwrap();
            let id = msg["id"].clone();
            match msg["method"].as_str() {
                Some("Target.setAutoAttach") if msg.get("sessionId").is_none() => {
                    let _ = ws.send(WsMessage::Text(json!({"id": id, "result": {}}).to_string().into())).await;
                    if msg.get("sessionId").is_some() {
                        continue;
                    }
                    let _ = ws.send(WsMessage::Text(json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "P1",
                            "targetInfo": {"targetId": "T1", "type": "page", "url": "https://example.com"}
                        }
                    }).to_string().into())).await;
                }
                Some("WebAuthn.enable") => {
                    let _ = ws.send(WsMessage::Text(json!({"id": id, "sessionId": "P1", "result": {}}).to_string().into())).await;
                }
                Some("WebAuthn.addVirtualAuthenticator") => {
                    let _ = ws.send(WsMessage::Text(json!({"id": id, "sessionId": "P1", "result": {"authenticatorId": "VA-1"}}).to_string().into())).await;
                    let _ = ws.send(WsMessage::Text(json!({
                        "method": "WebAuthn.credentialAdded",
                        "sessionId": "P1",
                        "params": {
                            "authenticatorId": "VA-1",
                            "credential": {
                                "credentialId": "dGVzdC1jcmVk",
                                "isResidentCredential": true,
                                "rpId": "example.com",
                                "privateKey": "LIVE_WS_PRIVATE_KEY",
                                "signCount": 1
                            }
                        }
                    }).to_string().into())).await;
                    persisted.notify_one();
                }
                Some("Input.insertText") => {
                    let _ = ws.send(WsMessage::Text(json!({"id": id, "sessionId": "P1", "result": {}}).to_string().into())).await;
                }
                _ => {}
            }
        }
    });

    let base = format!("http://127.0.0.1:{port}");
    let connector: CdpConnect = Arc::new(move || {
        let base = base.clone();
        Box::pin(async move { connect_via_websocket(&base).await })
    });
    let handle = spawn_authenticator(data.clone(), "ana".into(), connector);
    tokio::time::timeout(Duration::from_secs(5), persisted_rx.notified())
        .await
        .unwrap();

    // Poll briefly until coordinator writes browser-keys/ana.json.
    for _ in 0..50 {
        if !load(&data, "ana").passkeys.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let store = load(&data, "ana");
    assert_eq!(store.passkeys.len(), 1);
    assert_eq!(store.passkeys[0].rp_id, "example.com");
    assert_eq!(store.passkeys[0].id, "dGVzdC1jcmVk");

    // Also test typing a TOTP code over the live WebSocket!
    handle.type_totp("123456".into()).await.unwrap();
    drop(handle);
}

#[test]
fn tab_detach_mid_focus_probe_finalizes_batch_without_leaking() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = WebAuthnCoordinator::new(dir.path().to_path_buf(), "ana".into());

    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://one.example"}}
    }));
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S2", "targetInfo": {"targetId": "T2", "type": "page", "url": "https://two.example"}}
    }));

    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let probes = coord.on_command(CoordinatorCmd::TypeTotp {
        code: "654321".into(),
        reply: tx,
    });
    assert_eq!(probes.len(), 2);
    let s1_probe_id = probes[0]["id"].as_u64().unwrap();

    // S1 responds first (not visible/focused), batch still waits on S2.
    let mid = coord.on_cdp_message(&json!({
        "id": s1_probe_id,
        "result": {"result": {"value": {"visible": false, "focused": false}}}
    }));
    assert!(mid.is_empty());
    assert_eq!(coord.probes.len(), 1);

    // S2 detaches before responding to its probe -> batch finalizes immediately onto S1.
    let after_detach = coord.on_cdp_message(&json!({
        "method": "Target.detachedFromTarget",
        "params": {"sessionId": "S2"}
    }));
    assert_eq!(after_detach.len(), 1);
    assert_eq!(after_detach[0]["method"], "Input.insertText");
    assert_eq!(after_detach[0]["sessionId"], "S1");
    assert_eq!(after_detach[0]["params"]["text"], "654321");
    assert!(coord.probes.is_empty());
    assert!(!coord
        .pending
        .values()
        .any(|req| matches!(req, PendingRequest::ProbeFocus { .. })));

    let insert_id = after_detach[0]["id"].as_u64().unwrap();
    coord.on_cdp_message(&json!({"id": insert_id, "result": {}}));
    assert!(matches!(rx.try_recv(), Ok(Ok(()))));

    // If all tabs detach mid-probe, the batch resolves immediately with an error.
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S3", "targetInfo": {"targetId": "T3", "type": "page", "url": "https://three.example"}}
    }));
    let (tx2, mut rx2) = tokio::sync::oneshot::channel();
    let probes2 = coord.on_command(CoordinatorCmd::TypeTotp {
        code: "111222".into(),
        reply: tx2,
    });
    assert_eq!(probes2.len(), 2);
    coord.on_cdp_message(&json!({
        "method": "Target.detachedFromTarget",
        "params": {"sessionId": "S1"}
    }));
    coord.on_cdp_message(&json!({
        "method": "Target.detachedFromTarget",
        "params": {"sessionId": "S3"}
    }));
    assert!(coord.probes.is_empty());
    assert!(coord.pending.values().all(|req| !matches!(req, PendingRequest::ProbeFocus { .. })));
    assert!(matches!(rx2.try_recv(), Ok(Err(_))));
}

#[test]
fn add_virtual_auth_response_for_detached_session_does_not_replay_or_leak() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    upsert_passkey(
        data,
        "ana",
        StoredPasskey {
            id: "cred-existing".into(),
            rp_id: "stripe.com".into(),
            user_handle: Some("dXNlcjE=".into()),
            user_name: Some("ana@example.com".into()),
            private_key: "EXISTING_PKCS8_KEY".into(),
            is_resident_key: true,
            sign_count: 1,
            created_at_ms: 1000,
            last_used_at_ms: None,
        },
    )
    .unwrap();

    let mut coord = WebAuthnCoordinator::new(data.to_path_buf(), "ana".into());
    let msgs = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://stripe.com/login"}}
    }));
    let add_auth_id = msgs[1]["id"].as_u64().unwrap();

    // Tab detaches before WebAuthn.addVirtualAuthenticator response arrives.
    coord.on_cdp_message(&json!({
        "method": "Target.detachedFromTarget",
        "params": {"sessionId": "S1"}
    }));

    let replay = coord.on_cdp_message(&json!({
        "id": add_auth_id,
        "result": {"authenticatorId": "auth-detached"}
    }));
    assert!(replay.is_empty());
    assert!(coord.known_replayed.is_empty());
}

#[test]
fn encrypted_at_rest_round_trip_fresh_nonce_and_no_plaintext_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();

    let pk = StoredPasskey {
        id: "cred-enc-1".into(),
        rp_id: "github.com".into(),
        user_handle: Some("dXNlci1oYW5kbGU=".into()),
        user_name: Some("alice@example.com".into()),
        private_key: "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgSUPERPRIVATEKEY999".into(),
        is_resident_key: true,
        sign_count: 2,
        created_at_ms: 1_700_000_000_000,
        last_used_at_ms: Some(1_700_000_123_000),
    };
    assert!(upsert_passkey(data, "ana", pk.clone()).unwrap());
    let totp = add_totp(
        data,
        "ana",
        TotpDraft {
            issuer: "Stripe".into(),
            account: "ops@example.com".into(),
            secret: "JBSWY3DPEHPK3PXP".into(),
            digits: 6,
            period: 30,
            algorithm: TotpAlgorithm::Sha1,
        },
    )
    .unwrap();

    // Directory is 0700, .master.key is 0600, bot store file is 0600.
    let dir_mode = fs::metadata(data.join(DIR)).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    let key_path = master_key_path(data);
    assert!(key_path.exists());
    let key_mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(key_mode, 0o600);
    let store_path = file_path(data, "ana").unwrap();
    let file_mode = fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);

    // Raw file on disk is a v1 aes-256-gcm envelope and NEVER contains plaintext secrets or metadata.
    let raw1 = fs::read_to_string(&store_path).unwrap();
    assert!(!raw1.contains("SUPERPRIVATEKEY999"), "{raw1}");
    assert!(!raw1.contains("github.com"), "{raw1}");
    assert!(!raw1.contains("JBSWY3DPEHPK3PXP"), "{raw1}");
    assert!(!raw1.contains("alice@example.com"), "{raw1}");
    assert!(!raw1.contains("Stripe"), "{raw1}");
    let env1: EncryptedEnvelope = serde_json::from_str(&raw1).unwrap();
    assert_eq!(env1.v, 1);
    assert_eq!(env1.alg, "aes-256-gcm");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(&env1.nonce)
            .unwrap()
            .len(),
        12
    );

    // Round-trip decryption recovers both passkey and TOTP intact.
    let loaded = load_checked(data, "ana").unwrap();
    assert_eq!(loaded.passkeys, vec![pk]);
    assert_eq!(loaded.totp.len(), 1);
    assert_eq!(loaded.totp[0].id, totp.id);
    assert_eq!(loaded.totp[0].secret, "JBSWY3DPEHPK3PXP");

    // Subsequent write generates a fresh random 96-bit nonce and distinct ciphertext.
    assert!(record_passkey_assertion(data, "ana", "cred-enc-1", Some(3)).unwrap());
    let raw2 = fs::read_to_string(&store_path).unwrap();
    let env2: EncryptedEnvelope = serde_json::from_str(&raw2).unwrap();
    assert_ne!(env1.nonce, env2.nonce);
    assert_ne!(env1.ct, env2.ct);
}

#[test]
fn legacy_plaintext_json_migrates_transparently_to_encrypted() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let store_path = file_path(data, "legacy-bot").unwrap();
    fs::create_dir_all(store_path.parent().unwrap()).unwrap();

    let legacy_store = BotKeysStore {
        passkeys: vec![StoredPasskey {
            id: "cred-legacy".into(),
            rp_id: "google.com".into(),
            user_handle: Some("dXNlcg==".into()),
            user_name: Some("legacy@example.com".into()),
            private_key: "LEGACY_PLAINTEXT_PRIVATE_KEY".into(),
            is_resident_key: true,
            sign_count: 7,
            created_at_ms: 1_600_000_000_000,
            last_used_at_ms: Some(1_600_000_500_000),
        }],
        totp: vec![StoredTotp {
            id: "totp-legacy".into(),
            issuer: "GitHub".into(),
            account: "legacy@example.com".into(),
            secret: "JBSWY3DPEHPK3PXP".into(),
            digits: 6,
            period: 30,
            algorithm: TotpAlgorithm::Sha1,
            created_at_ms: 1_600_000_000_000,
        }],
    };
    let legacy_bytes = serde_json::to_vec_pretty(&legacy_store).unwrap();
    fs::write(&store_path, &legacy_bytes).unwrap();
    assert!(fs::read_to_string(&store_path)
        .unwrap()
        .contains("LEGACY_PLAINTEXT_PRIVATE_KEY"));

    // Reading legacy plaintext succeeds without losing any passkeys or TOTP keys and migrates on disk.
    let loaded = load_checked(data, "legacy-bot").unwrap();
    assert_eq!(loaded.passkeys.len(), 1);
    assert_eq!(loaded.passkeys[0].id, "cred-legacy");
    assert_eq!(loaded.passkeys[0].rp_id, "google.com");
    assert_eq!(loaded.passkeys[0].private_key, "LEGACY_PLAINTEXT_PRIVATE_KEY");
    assert_eq!(loaded.totp.len(), 1);
    assert_eq!(loaded.totp[0].secret, "JBSWY3DPEHPK3PXP");

    // File on disk is now an encrypted v1 envelope with mode 0600 and zero plaintext secrets.
    let migrated_raw = fs::read_to_string(&store_path).unwrap();
    assert!(!migrated_raw.contains("LEGACY_PLAINTEXT_PRIVATE_KEY"), "{migrated_raw}");
    assert!(!migrated_raw.contains("JBSWY3DPEHPK3PXP"), "{migrated_raw}");
    assert!(!migrated_raw.contains("google.com"), "{migrated_raw}");
    let env: EncryptedEnvelope = serde_json::from_str(&migrated_raw).unwrap();
    assert_eq!(env.v, 1);
    assert_eq!(env.alg, "aes-256-gcm");
    let file_mode = fs::metadata(&store_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);

    // Subsequent load still decrypts cleanly.
    let reloaded = load_checked(data, "legacy-bot").unwrap();
    assert_eq!(reloaded.passkeys, legacy_store.passkeys);
    assert_eq!(reloaded.totp, legacy_store.totp);
}

#[test]
fn tampered_ciphertext_wrong_key_and_cross_bot_swap_fail_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();

    let pk = StoredPasskey {
        id: "cred-secret".into(),
        rp_id: "stripe.com".into(),
        user_handle: Some("dXNlcg==".into()),
        user_name: Some("ops@example.com".into()),
        private_key: "DO_NOT_LEAK_THIS_KEY_MATERIAL".into(),
        is_resident_key: true,
        sign_count: 1,
        created_at_ms: 1_700_000_000_000,
        last_used_at_ms: None,
    };
    upsert_passkey(data, "bot-a", pk.clone()).unwrap();
    let bot_a_path = file_path(data, "bot-a").unwrap();
    let original_bytes = fs::read(&bot_a_path).unwrap();

    // 1) Cross-bot file swap (AAD mismatch: encrypted for bot-a, read as bot-b).
    let bot_b_path = file_path(data, "bot-b").unwrap();
    fs::write(&bot_b_path, &original_bytes).unwrap();
    let swap_err = load_checked(data, "bot-b").unwrap_err();
    assert!(!swap_err.contains("DO_NOT_LEAK_THIS_KEY_MATERIAL"), "{swap_err}");
    assert!(list_views(data, "bot-b").is_err());
    // Refuses to clobber a locked/mismatched store on write.
    assert!(upsert_passkey(data, "bot-b", pk.clone()).is_err());
    assert_eq!(fs::read(&bot_b_path).unwrap(), original_bytes);

    // 2) Tampered ciphertext flips a byte in `ct` -> GCM tag check fails cleanly.
    let mut env: EncryptedEnvelope = serde_json::from_slice(&original_bytes).unwrap();
    let mut ct = base64::engine::general_purpose::STANDARD
        .decode(&env.ct)
        .unwrap();
    ct[0] ^= 0xff;
    env.ct = base64::engine::general_purpose::STANDARD.encode(&ct);
    fs::write(&bot_a_path, serde_json::to_vec(&env).unwrap()).unwrap();
    let tamper_err = load_checked(data, "bot-a").unwrap_err();
    assert!(!tamper_err.contains("DO_NOT_LEAK_THIS_KEY_MATERIAL"), "{tamper_err}");
    assert!(list_views(data, "bot-a").is_err());

    // Restore valid bot-a file and verify it decrypts again.
    fs::write(&bot_a_path, &original_bytes).unwrap();
    assert_eq!(load_checked(data, "bot-a").unwrap().passkeys.len(), 1);

    // 3) Dedicated subkey derivation from vault key file + wrong vault key rejection.
    let key1_path = dir.path().join("vault1.key");
    let key2_path = dir.path().join("vault2.key");
    fs::write(&key1_path, "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n").unwrap();
    fs::set_permissions(&key1_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&key2_path, "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210\n").unwrap();
    fs::set_permissions(&key2_path, fs::Permissions::from_mode(0o600)).unwrap();

    update_store_with_key_file(data, "vault-bot", Some(&key1_path), |store| {
        store.passkeys.push(pk.clone());
        Ok((true, ()))
    })
    .unwrap();
    // Subkey differs from raw vault key (domain-separated HMAC-SHA256).
    let raw_key1 = read_hex_key_file(&key1_path).unwrap();
    assert_ne!(derive_subkey(&raw_key1), raw_key1);

    let ok_store = load_checked_with_key_file(data, "vault-bot", Some(&key1_path)).unwrap();
    assert_eq!(ok_store.passkeys.len(), 1);
    let wrong_key_err = load_checked_with_key_file(data, "vault-bot", Some(&key2_path)).unwrap_err();
    assert!(!wrong_key_err.contains("DO_NOT_LEAK_THIS_KEY_MATERIAL"), "{wrong_key_err}");
}

#[test]
fn stores_from_before_the_vault_key_still_open_and_move_to_it_on_the_next_save() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let passkey = |id: &str| StoredPasskey {
        id: id.into(),
        rp_id: "example.com".into(),
        user_handle: None,
        user_name: None,
        private_key: "FIXTURE_KEY".into(),
        is_resident_key: true,
        sign_count: 1,
        created_at_ms: 1_000,
        last_used_at_ms: None,
    };
    // Saved with the browser keys' own key, before the workspace had a vault key.
    upsert_passkey(data, "ana", passkey("before")).unwrap();
    let vault_key = data.join("vault-key");
    assert_eq!(crate::vault::ensure_key(&vault_key, &data.join("workspace.sqlite3")), Ok(true));
    assert_eq!(load_checked_with_key_file(data, "ana", Some(&vault_key)).unwrap().passkeys.len(), 1);

    update_store_with_key_file(data, "ana", Some(&vault_key), |store| {
        store.passkeys.push(passkey("after"));
        Ok((true, ()))
    })
    .unwrap();
    fs::remove_file(master_key_path(data)).unwrap();
    assert_eq!(load_checked_with_key_file(data, "ana", Some(&vault_key)).unwrap().passkeys.len(), 2);
}

#[test]
fn cdp_coordinator_falls_back_on_filter_and_add_credential_user_name_errors() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();

    upsert_passkey(
        data,
        "ana",
        StoredPasskey {
            id: "cred-fallback".into(),
            rp_id: "google.com".into(),
            user_handle: Some("dXNlcg==".into()),
            user_name: Some("ana@example.com".into()),
            private_key: "FALLBACK_PKCS8_KEY".into(),
            is_resident_key: true,
            sign_count: 1,
            created_at_ms: 1_000,
            last_used_at_ms: None,
        },
    )
    .unwrap();

    let mut coord = WebAuthnCoordinator::new(data.to_path_buf(), "ana".into());
    let init = coord.on_connected();
    let set_attach_id = init[0]["id"].as_u64().unwrap();
    assert!(init[0]["params"].get("filter").is_some());

    // Older Chrome rejects `filter` on Target.setAutoAttach -> coordinator retries without `filter`.
    let retry_attach = coord.on_cdp_message(&json!({
        "id": set_attach_id,
        "error": {"code": -32602, "message": "Invalid filter"}
    }));
    assert_eq!(retry_attach.len(), 1);
    assert_eq!(retry_attach[0]["method"], "Target.setAutoAttach");
    assert!(retry_attach[0]["params"].get("filter").is_none());

    // Attach page + create virtual authenticator -> replays credential with userName first.
    let attach = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://accounts.google.com"}}
    }));
    let add_auth_id = attach[1]["id"].as_u64().unwrap();
    let replay = coord.on_cdp_message(&json!({
        "id": add_auth_id,
        "result": {"authenticatorId": "auth-1"}
    }));
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0]["params"]["credential"]["userName"], "ana@example.com");
    assert_eq!(replay[0]["params"]["credential"]["userHandle"], "dXNlcg==");
    let add_cred_id = replay[0]["id"].as_u64().unwrap();

    // Older Chrome rejects `userName` on WebAuthn.addCredential -> retries cleanly without `userName`.
    let retry_cred = coord.on_cdp_message(&json!({
        "id": add_cred_id,
        "error": {"code": -32602, "message": "Unknown field userName"}
    }));
    assert_eq!(retry_cred.len(), 1);
    assert_eq!(retry_cred[0]["method"], "WebAuthn.addCredential");
    assert!(retry_cred[0]["params"]["credential"].get("userName").is_none());
    assert_eq!(retry_cred[0]["params"]["credential"]["userHandle"], "dXNlcg==");
}

#[test]
fn cdp_coordinator_probe_page_selection_predicates_and_target_closed() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = WebAuthnCoordinator::new(dir.path().to_path_buf(), "ana".into());

    // Before Target.setAutoAttach succeeds, missing target_id reports reconnecting (not TargetClosed).
    let init = coord.on_connected();
    let attach_id = init[0]["id"].as_u64().unwrap();
    let (tx0, mut rx0) = tokio::sync::oneshot::channel();
    assert!(
        coord
            .on_command(CoordinatorCmd::ProbePage {
                query: PageProbeQuery {
                    target_id: Some("T-missing".into()),
                    ..Default::default()
                },
                reply: tx0,
            })
            .is_empty()
    );
    assert!(rx0.try_recv().unwrap().is_err());

    // Complete setAutoAttach and attach two tabs.
    coord.on_cdp_message(&json!({"id": attach_id, "result": {}}));
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://one.example"}}
    }));
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S2", "targetInfo": {"targetId": "T2", "type": "page", "url": "https://two.example/2fa"}}
    }));

    // Baseline probe with no target_id probes both tabs and picks the visible+focused one (S2).
    let (tx1, mut rx1) = tokio::sync::oneshot::channel();
    let cmds = coord.on_command(CoordinatorCmd::ProbePage {
        query: PageProbeQuery {
            text_appears_lower: Some("welcome \"friend\"".into()),
            text_gone_lower: Some("check your phone".into()),
            include_content_hash: true,
            ..Default::default()
        },
        reply: tx1,
    });
    assert_eq!(cmds.len(), 2);
    let expr = cmds[0]["params"]["expression"].as_str().unwrap();
    assert!(expr.contains("textAppears: _t.includes(\"welcome \\\"friend\\\"\")"), "{expr}");
    assert!(expr.contains("textGonePresent: _t.includes(\"check your phone\")"), "{expr}");
    assert!(expr.contains("timeOrigin:"), "{expr}");
    assert!(expr.contains("contentHash: _contentHash"), "{expr}");
    assert!(expr.contains("iframeSig: _iframeSig"), "{expr}");
    // Strictly read-only: never returns raw innerText and never reads form control `.value`!
    assert!(!expr.contains("innerText:"), "{expr}");
    assert!(!expr.contains(".value"), "{expr}");

    coord.on_cdp_message(&json!({
        "id": cmds[0]["id"],
        "result": {"result": {"value": {
            "visible": false, "focused": false,
            "url": "https://one.example", "title": "One", "readyState": "complete",
            "timeOrigin": "1733750000100.5",
            "textAppears": false, "textGonePresent": false,
            "contentHash": "aaaaaaaaaaaaaaaa", "iframeSig": "0:"
        }}}
    }));
    coord.on_cdp_message(&json!({
        "id": cmds[1]["id"],
        "result": {"result": {"value": {
            "visible": true, "focused": true,
            "url": "https://two.example/2fa", "title": "Approve", "readyState": "complete",
            "timeOrigin": "1733750000200.25",
            "textAppears": false, "textGonePresent": true,
            "contentHash": "0123456789abcdef", "iframeSig": "1:https://3ds.bank.example/auth"
        }}}
    }));
    let PageProbeOutcome::Tab(snap) = rx1.try_recv().unwrap().unwrap() else {
        panic!("expected Tab snapshot");
    };
    assert_eq!(snap.target_id, "T2");
    assert_eq!(snap.url, "https://two.example/2fa");
    assert_eq!(snap.time_origin.as_deref(), Some("1733750000200.25"));
    assert_eq!(snap.text_appears_match, Some(false));
    assert_eq!(snap.text_gone_present, Some(true));
    assert_eq!(snap.content_hash.as_deref(), Some("0123456789abcdef"));
    assert_eq!(
        snap.iframe_sig.as_deref(),
        Some("1:https://3ds.bank.example/auth")
    );

    // tab_index=0 targets only S1 (single evaluate).
    let (tx_idx, mut rx_idx) = tokio::sync::oneshot::channel();
    let idx_cmds = coord.on_command(CoordinatorCmd::ProbePage {
        query: PageProbeQuery {
            tab_index: Some(0),
            ..Default::default()
        },
        reply: tx_idx,
    });
    assert_eq!(idx_cmds.len(), 1);
    assert_eq!(idx_cmds[0]["sessionId"], "S1");
    coord.on_cdp_message(&json!({
        "id": idx_cmds[0]["id"],
        "result": {"result": {"value": {
            "visible": true, "focused": false,
            "url": "https://one.example", "title": "One", "readyState": "complete",
            "timeOrigin": 1733750000300u64,
            "textAppears": null, "textGonePresent": null
        }}}
    }));
    let PageProbeOutcome::Tab(snap1) = rx_idx.try_recv().unwrap().unwrap() else {
        panic!("expected S1 snapshot");
    };
    assert_eq!(snap1.target_id, "T1");
    assert_eq!(snap1.time_origin.as_deref(), Some("1733750000300"));

    // Transient navigation error on S2 returns Err (NOT TargetClosed).
    let (tx_nav, mut rx_nav) = tokio::sync::oneshot::channel();
    let nav_cmds = coord.on_command(CoordinatorCmd::ProbePage {
        query: PageProbeQuery {
            target_id: Some("T2".into()),
            ..Default::default()
        },
        reply: tx_nav,
    });
    assert_eq!(nav_cmds.len(), 1);
    coord.on_cdp_message(&json!({
        "id": nav_cmds[0]["id"],
        "error": {"code": -32000, "message": "Execution context was destroyed."}
    }));
    assert!(rx_nav.try_recv().unwrap().is_err());

    // Popup S2 detaches mid-probe -> resolves immediately as TargetClosed!
    let (tx_mid, mut rx_mid) = tokio::sync::oneshot::channel();
    let mid_cmds = coord.on_command(CoordinatorCmd::ProbePage {
        query: PageProbeQuery {
            target_id: Some("T2".into()),
            ..Default::default()
        },
        reply: tx_mid,
    });
    assert_eq!(mid_cmds.len(), 1);
    coord.on_cdp_message(&json!({
        "method": "Target.detachedFromTarget",
        "params": {"sessionId": "S2"}
    }));
    assert_eq!(
        rx_mid.try_recv().unwrap().unwrap(),
        PageProbeOutcome::TargetClosed
    );

    // Subsequent probe for closed T2 returns TargetClosed immediately without sending CDP messages.
    let (tx_after, mut rx_after) = tokio::sync::oneshot::channel();
    assert!(
        coord
            .on_command(CoordinatorCmd::ProbePage {
                query: PageProbeQuery {
                    target_id: Some("T2".into()),
                    ..Default::default()
                },
                reply: tx_after,
            })
            .is_empty()
    );
    assert_eq!(
        rx_after.try_recv().unwrap().unwrap(),
        PageProbeOutcome::TargetClosed
    );
}

#[test]
fn cookie_dismissal_registers_in_pages_and_nested_iframe_targets() {
    let dir = tempfile::tempdir().unwrap();
    let mut coordinator = WebAuthnCoordinator::new(dir.path().into(), "ana".into());
    for (target_type, id, parent) in [
        ("page", "page", Value::Null),
        ("iframe", "frame", json!("page")),
        ("iframe", "nested", json!("frame")),
    ] {
        let messages = coordinator.on_cdp_message(&json!({
            "method": "Target.attachedToTarget",
            "sessionId": parent,
            "params": {
                "sessionId": id,
                "targetInfo": {"targetId": id, "type": target_type, "url": "about:blank"}
            }
        }));
        let install_index = messages
            .iter()
            .position(|msg| msg["method"] == "Page.addScriptToEvaluateOnNewDocument")
            .unwrap();
        assert_eq!(messages[install_index - 1]["method"], "Runtime.enable");
        let install = &messages[install_index];
        assert_eq!(install["sessionId"], id);
        assert_eq!(install["params"]["runImmediately"], true);
        assert_eq!(install["params"]["worldName"], "swarmhub-cookie-dismiss");
        assert!(
            install["params"]["source"]
                .as_str()
                .unwrap()
                .contains("MutationObserver")
        );
        let attach = messages
            .iter()
            .find(|msg| msg["method"] == "Target.setAutoAttach")
            .unwrap();
        assert_eq!(attach["sessionId"], id);
        assert_eq!(attach["params"]["filter"][0]["type"], "iframe");
        assert_eq!(
            messages.iter().any(|msg| msg["method"] == "WebAuthn.enable"),
            target_type == "page"
        );
    }
}

#[test]
fn page_probe_content_hash_ignores_timers_and_inputs_and_sanitizes_iframes() {
    let expr = page_probe_expression(&PageProbeQuery {
        include_content_hash: true,
        ..Default::default()
    });
    assert!(expr.contains("0xcbf29ce484222325n"), "{expr}");
    assert!(expr.contains("0x100000001b3n"), "{expr}");
    assert!(
        expr.contains(
            "input,textarea,select,[contenteditable=\"\"],[contenteditable=\"true\"],[contenteditable=\"plaintext-only\"],script,style,noscript,svg"
        ),
        "{expr}"
    );
    assert!(
        !expr.contains("[contenteditable],"),
        "must not skip bare [contenteditable] (which would skip contenteditable=\"false\"): {expr}"
    );
    assert!(expr.contains(".isContentEditable"), "{expr}");
    assert!(!expr.contains(".value"), "must never read form input .value: {expr}");

    // When Node.js is available, execute the exact generated JS probe expression against a
    // synthetic DOM to prove countdown ticks and input typing keep contentHash unchanged
    // while visible text (including contenteditable="false" wrappers) / iframe changes update
    // contentHash / iframeSig safely, and verify memoization + whitespace fast-path + node cap.
    let harness = r#"
const expr = process.env.PROBE_EXPR;
function runCase(c) {
  let closestCalls = 0;
  let styleCalls = 0;
  const computeEditable = (el) => {
    for (let cur = el; cur; cur = cur.parentElement) {
      const ce = cur.getAttribute('contenteditable');
      if (ce !== null) {
        const low = String(ce).toLowerCase();
        if (low === '' || low === 'true' || low === 'plaintext-only') return true;
        if (low === 'false') return false;
      }
    }
    return false;
  };
  const mkEl = (tag, opts = {}) => {
    const el = {
      nodeType: 1,
      tagName: tag.toUpperCase(),
      hidden: !!opts.hidden,
      attrs: opts.attrs || {},
      style: opts.style || {},
      parentElement: opts.parent || null,
      value: opts.value || '',
      getAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k) ? this.attrs[k] : null; },
      closest(sel) {
        closestCalls++;
        const parts = sel.split(',').map(s => s.trim());
        for (let cur = this; cur; cur = cur.parentElement) {
          for (const p of parts) {
            if (p === '[contenteditable=""]' && cur.getAttribute('contenteditable') === '') return cur;
            if (p === '[contenteditable="true"]' && cur.getAttribute('contenteditable') === 'true') return cur;
            if (p === '[contenteditable="plaintext-only"]' && cur.getAttribute('contenteditable') === 'plaintext-only') return cur;
            if (p === '[aria-hidden="true"]' && cur.getAttribute('aria-hidden') === 'true') return cur;
            if (p === '[hidden]' && cur.hidden) return cur;
            if (cur.tagName.toLowerCase() === p) return cur;
          }
        }
        return null;
      },
    };
    el.isContentEditable = Object.prototype.hasOwnProperty.call(opts, 'isContentEditable')
      ? !!opts.isContentEditable
      : computeEditable(el);
    return el;
  };
  const body = mkEl('body');
  const nodes = [];
  if (c.customNodes) {
    c.customNodes(mkEl, body, nodes);
  } else {
    for (const t of c.texts) {
      let parent = body;
      if (t.wrapper) {
        parent = mkEl(t.wrapper.tag || 'div', { hidden: t.wrapper.hidden, attrs: t.wrapper.attrs, style: t.wrapper.style, parent: body });
      }
      const el = mkEl(t.tag || 'div', { hidden: t.hidden, attrs: t.attrs, style: t.style, parent, value: t.value });
      nodes.push({ nodeType: 3, nodeValue: t.text, parentElement: el });
    }
  }
  const iframes = (c.iframes || []).map(f => mkEl('iframe', { hidden: f.hidden, attrs: { src: f.src, ...(f.attrs || {}) }, style: f.style, parent: body }));
  global.location = { href: 'https://bank.example/verify?secret=tok123#frag' };
  global.performance = { timeOrigin: 1000 };
  global.getComputedStyle = (el) => { styleCalls++; return el.style || {}; };
  global.document = {
    visibilityState: 'visible',
    hasFocus: () => true,
    title: 'Verify',
    readyState: 'complete',
    body,
    createTreeWalker: () => { let i = 0; return { nextNode: () => i < nodes.length ? nodes[i++] : null }; },
    querySelectorAll: (sel) => sel === 'iframe' ? iframes : [],
  };
  const result = eval(expr);
  return { result, closestCalls, styleCalls };
}
const base = runCase({
  texts: [
    { tag: 'p', wrapper: { tag: 'div', attrs: { contenteditable: 'false' } }, text: 'Approve sign-in on your phone. Expires in 01:59 (45 seconds / 45s).' },
    { tag: 'input', attrs: { type: 'password' }, value: 'SuperSecretPwd1', text: 'SuperSecretPwd1' },
    { tag: 'textarea', value: 'SecretNote', text: 'SecretNote' },
    { tag: 'div', attrs: { contenteditable: 'true' }, text: 'EditableTrueSecret' },
    { tag: 'div', attrs: { contenteditable: '' }, text: 'EditableEmptySecret' },
    { tag: 'div', attrs: { contenteditable: 'plaintext-only' }, text: 'EditablePlainSecret' },
    { tag: 'span', wrapper: { tag: 'div', attrs: { contenteditable: 'TRUE' } }, text: 'EditableInheritedSecret' },
    { tag: 'span', attrs: { 'aria-hidden': 'true' }, text: 'hidden-a' },
    { tag: 'span', style: { display: 'none' }, text: 'hidden-b' },
  ],
  iframes: [{ src: 'https://user:pass@3ds.bank.example/challenge?token=SECRET_Q#frag' }],
});
const tick = runCase({
  texts: [
    { tag: 'p', wrapper: { tag: 'div', attrs: { contenteditable: 'false' } }, text: 'Approve sign-in on your phone. Expires in 01:58 (44 seconds / 44s).' },
    { tag: 'input', attrs: { type: 'password' }, value: 'DifferentPwd2', text: 'DifferentPwd2' },
    { tag: 'textarea', value: 'ChangedNote', text: 'ChangedNote' },
    { tag: 'div', attrs: { contenteditable: 'true' }, text: 'ChangedEditableTrue' },
    { tag: 'div', attrs: { contenteditable: '' }, text: 'ChangedEditableEmpty' },
    { tag: 'div', attrs: { contenteditable: 'plaintext-only' }, text: 'ChangedEditablePlain' },
    { tag: 'span', wrapper: { tag: 'div', attrs: { contenteditable: 'TRUE' } }, text: 'ChangedInherited' },
    { tag: 'span', attrs: { 'aria-hidden': 'true' }, text: 'hidden-c' },
    { tag: 'span', style: { display: 'none' }, text: 'hidden-d' },
  ],
  iframes: [{ src: 'https://other:pw@3ds.bank.example/challenge?token=OTHER_Q#frag2' }],
});
const ceFalseChanged = runCase({
  texts: [
    { tag: 'p', wrapper: { tag: 'div', attrs: { contenteditable: 'false' } }, text: 'Payment approved inside non-editable modal!' },
  ],
  iframes: [{ src: 'https://user:pass@3ds.bank.example/challenge?token=SECRET_Q#frag' }],
});
const approved = runCase({
  texts: [{ tag: 'p', text: 'Payment approved! Redirecting...' }],
  iframes: [],
});
const perf = runCase({
  customNodes: (mkEl, body, nodes) => {
    let cur = body;
    for (let d = 0; d < 5; d++) cur = mkEl('div', { parent: cur });
    const shared = cur;
    for (let i = 0; i < 40; i++) {
      nodes.push({ nodeType: 3, nodeValue: '   \n\t  ', parentElement: shared });
    }
    for (let i = 0; i < 50; i++) {
      nodes.push({ nodeType: 3, nodeValue: 'item ' + i, parentElement: shared });
    }
  },
});
const cappedA = runCase({
  customNodes: (mkEl, body, nodes) => {
    const p = mkEl('p', { parent: body });
    for (let i = 0; i < 4005; i++) {
      nodes.push({ nodeType: 3, nodeValue: i < 4000 ? 'x' : 'tail-A', parentElement: p });
    }
  },
});
const cappedB = runCase({
  customNodes: (mkEl, body, nodes) => {
    const p = mkEl('p', { parent: body });
    for (let i = 0; i < 4005; i++) {
      nodes.push({ nodeType: 3, nodeValue: i < 4000 ? 'x' : 'tail-B', parentElement: p });
    }
  },
});
console.log(JSON.stringify({
  base: base.result,
  tick: tick.result,
  ceFalseChanged: ceFalseChanged.result,
  approved: approved.result,
  perfClosest: perf.closestCalls,
  perfStyle: perf.styleCalls,
  cappedA: cappedA.result.contentHash,
  cappedB: cappedB.result.contentHash,
  cappedClosest: cappedA.closestCalls,
}));
"#;
    if let Ok(output) = std::process::Command::new("node")
        .arg("-e")
        .arg(harness)
        .env("PROBE_EXPR", &expr)
        .output()
    {
        assert!(
            output.status.success(),
            "node probe harness failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
        let base_hash = parsed["base"]["contentHash"].as_str().unwrap();
        let tick_hash = parsed["tick"]["contentHash"].as_str().unwrap();
        let ce_false_hash = parsed["ceFalseChanged"]["contentHash"].as_str().unwrap();
        let approved_hash = parsed["approved"]["contentHash"].as_str().unwrap();
        assert_eq!(base_hash.len(), 16, "{parsed}");
        assert_eq!(
            base_hash, tick_hash,
            "countdown tick + typing in inputs/contenteditable must NOT change contentHash: {parsed}"
        );
        assert_ne!(
            base_hash, ce_false_hash,
            "text inside contenteditable=\"false\" wrapper MUST be hashed: {parsed}"
        );
        assert_ne!(
            base_hash, approved_hash,
            "real visible text change MUST change contentHash: {parsed}"
        );
        // Whitespace-only text nodes skip closest() completely; memoized _isHidden calls
        // getComputedStyle at most once per unique element (body + 5 nested divs = 6).
        assert_eq!(parsed["perfClosest"].as_u64(), Some(50), "{parsed}");
        assert_eq!(parsed["perfStyle"].as_u64(), Some(6), "{parsed}");
        // Non-empty scanned text nodes are capped at 4000.
        assert_eq!(parsed["cappedA"], parsed["cappedB"], "{parsed}");
        assert_eq!(parsed["cappedClosest"].as_u64(), Some(4000), "{parsed}");

        let base_iframe = parsed["base"]["iframeSig"].as_str().unwrap();
        let tick_iframe = parsed["tick"]["iframeSig"].as_str().unwrap();
        let approved_iframe = parsed["approved"]["iframeSig"].as_str().unwrap();
        assert_eq!(base_iframe, "1:https://3ds.bank.example/challenge");
        assert_eq!(base_iframe, tick_iframe);
        assert!(!base_iframe.contains("SECRET_Q") && !base_iframe.contains("user:pass"));
        assert_eq!(approved_iframe, "0:");
        let raw_json = parsed.to_string();
        assert!(!raw_json.contains("SuperSecretPwd1"));
        assert!(!raw_json.contains("DifferentPwd2"));
        assert!(!raw_json.contains("EditableTrueSecret"));
        assert!(!raw_json.contains("EditableEmptySecret"));
        assert!(!raw_json.contains("EditablePlainSecret"));
        assert!(!raw_json.contains("EditableInheritedSecret"));
    }
}

fn attach_mock_proxy_extension(coord: &mut WebAuthnCoordinator, sid: &str) {
    let msgs = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": sid,
            "targetInfo": {
                "targetId": "EXT-T1",
                "type": "service_worker",
                "url": "chrome-extension://abcdefghijklmnopabcdefghijklmnop/background.js"
            }
        }
    }));
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0]["method"], "Runtime.enable");
    assert_eq!(msgs[1]["method"], "Runtime.addBinding");
    assert_eq!(msgs[1]["params"]["name"], WEBAUTHN_PROXY_BINDING);
    assert_eq!(msgs[2]["method"], "Runtime.evaluate");
    let probe_id = msgs[2]["id"].as_u64().unwrap();
    let after_probe = coord.on_cdp_message(&json!({
        "id": probe_id,
        "result": { "result": { "value": { "ok": true, "attached": false, "pendingCount": 0, "version": 1 } } }
    }));
    assert!(after_probe.is_empty(), "extension must stay detached on init");
}

#[test]
fn iphone_ceremony_pauses_virtual_webauthn_and_unconditionally_restores_persisted_passkeys() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();

    let saved = StoredPasskey {
        id: "persisted-cred-1".into(),
        rp_id: "github.com".into(),
        user_handle: Some("dXNlcjE=".into()),
        user_name: Some("alex@example.com".into()),
        private_key: "PERSISTED_PRIVATE_KEY_DO_NOT_TOUCH".into(),
        is_resident_key: true,
        sign_count: 4,
        created_at_ms: 1_700_000_000_000,
        last_used_at_ms: None,
    };
    upsert_passkey(data, "ana", saved.clone()).unwrap();

    let mut coord = WebAuthnCoordinator::new(data.to_path_buf(), "ana".into());
    let init = coord.on_connected();
    assert_eq!(init[0]["method"], "Target.setAutoAttach");

    // Extension attaches but stays DETACHED by default; page tab gets normal virtual passkey replay.
    attach_mock_proxy_extension(&mut coord, "EXT1");
    let tab_msgs = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://idmsa.apple.com/signin"}}
    }));
    assert_eq!(tab_msgs[0]["method"], "WebAuthn.enable");
    assert_eq!(tab_msgs[1]["method"], "WebAuthn.addVirtualAuthenticator");
    let add_auth_id = tab_msgs[1]["id"].as_u64().unwrap();
    let replay = coord.on_cdp_message(&json!({ "id": add_auth_id, "result": { "authenticatorId": "auth-1" } }));
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0]["method"], "WebAuthn.addCredential");

    // Start ceremony -> disables virtual WebAuthn first, waits for disable ACK, THEN attaches extension.
    let (start_tx, mut start_rx) = oneshot::channel();
    let start_cmds = coord.on_command(CoordinatorCmd::StartIphoneCeremony {
        ttl_ms: 120_000,
        reply: start_tx,
    });
    assert_eq!(start_cmds.len(), 1);
    assert_eq!(start_cmds[0]["method"], "WebAuthn.disable");
    assert_eq!(start_cmds[0]["sessionId"], "S1");
    assert!(start_rx.try_recv().is_err(), "must not finish start before attach");

    // Opening a new tab while paused must NOT call WebAuthn.enable.
    let paused_tab = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S2", "targetInfo": {"targetId": "T2", "type": "page", "url": "https://apple.com"}}
    }));
    assert!(
        !paused_tab.iter().any(|m| m["method"] == "WebAuthn.enable"),
        "must not enable virtual WebAuthn while ceremony is active: {paused_tab:?}"
    );

    // Disable finishes -> coordinator calls extension attach().
    let disable_id = start_cmds[0]["id"].as_u64().unwrap();
    let attach_cmds = coord.on_cdp_message(&json!({ "id": disable_id, "result": {} }));
    assert_eq!(attach_cmds.len(), 1);
    assert_eq!(attach_cmds[0]["sessionId"], "EXT1");
    assert_eq!(attach_cmds[0]["method"], "Runtime.evaluate");
    assert!(attach_cmds[0]["params"]["expression"].as_str().unwrap().contains(".attach()"));

    let attach_id = attach_cmds[0]["id"].as_u64().unwrap();
    coord.on_cdp_message(&json!({
        "id": attach_id,
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let started = start_rx.try_recv().unwrap().unwrap();
    assert_eq!(started.state, IphoneCeremonyState::WaitingForRequest);

    // Second concurrent start is refused with conflict while first is active.
    let (dup_tx, mut dup_rx) = oneshot::channel();
    assert!(coord
        .on_command(CoordinatorCmd::StartIphoneCeremony {
            ttl_ms: 120_000,
            reply: dup_tx,
        })
        .is_empty());
    assert!(dup_rx.try_recv().unwrap().is_err());

    // Extension emits onGetRequest with empty origin (real Chrome GetRequest shape) -> probes active tabs for origin.
    let binding_payload = json!({
        "event": "get_request",
        "request_id": 42,
        "kind": "get",
        "request_details_json": "{\"challenge\":\"abc\",\"rpId\":\"apple.com\"}",
        "origin": "",
        "rp_id": "apple.com"
    });
    let probe_cmds = coord.on_cdp_message(&json!({
        "method": "Runtime.bindingCalled",
        "sessionId": "EXT1",
        "params": { "name": WEBAUTHN_PROXY_BINDING, "payload": binding_payload.to_string() }
    }));
    assert_eq!(probe_cmds.len(), 2);
    for (idx, p) in probe_cmds.iter().enumerate() {
        let origin = if p["sessionId"] == "S1" { "https://idmsa.apple.com" } else { "https://apple.com" };
        coord.on_cdp_message(&json!({
            "id": p["id"].as_u64().unwrap(),
            "result": { "result": { "value": { "visible": idx == 0, "focused": idx == 0, "origin": origin } } }
        }));
    }
    let st = coord.ceremony_status();
    assert_eq!(st.state, IphoneCeremonyState::RequestReady);
    let req = st.request.unwrap();
    assert_eq!(req.request_id, 42);
    assert_eq!(req.kind, "get");
    assert_eq!(req.rp_id, "apple.com");
    assert_eq!(req.origin, "https://idmsa.apple.com");

    // Complete ceremony -> sends complete() to extension -> unconditionally restores virtual WebAuthn on BOTH tabs.
    let (comp_tx, mut comp_rx) = oneshot::channel();
    let comp_cmds = coord.on_command(CoordinatorCmd::CompleteIphoneCeremony {
        ceremony_id: started.ceremony_id.clone(),
        request_id: 42,
        payload: IphoneCompletePayload::ResponseJson("{\"id\":\"ok\"}".into()),
        reply: comp_tx,
    });
    assert_eq!(comp_cmds.len(), 1);
    assert_eq!(comp_cmds[0]["sessionId"], "EXT1");
    let comp_id = comp_cmds[0]["id"].as_u64().unwrap();
    let restore_cmds = coord.on_cdp_message(&json!({
        "id": comp_id,
        "result": { "result": { "value": { "ok": true, "attached": false } } }
    }));
    assert_eq!(comp_rx.try_recv().unwrap().unwrap(), IphoneCeremonyState::Completed);

    // Both S1 and S2 receive WebAuthn.enable + WebAuthn.addVirtualAuthenticator.
    let enables: Vec<_> = restore_cmds
        .iter()
        .filter(|m| m["method"] == "WebAuthn.enable")
        .collect();
    let adds: Vec<_> = restore_cmds
        .iter()
        .filter(|m| m["method"] == "WebAuthn.addVirtualAuthenticator")
        .collect();
    assert_eq!(enables.len(), 2);
    assert_eq!(adds.len(), 2);

    // Replying to addVirtualAuthenticator replays persisted passkey from disk intact!
    let replayed = coord.on_cdp_message(&json!({
        "id": adds[0]["id"].as_u64().unwrap(),
        "result": { "authenticatorId": "auth-restored-1" }
    }));
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0]["method"], "WebAuthn.addCredential");
    assert_eq!(replayed[0]["params"]["credential"]["credentialId"], "persisted-cred-1");
    assert_eq!(replayed[0]["params"]["credential"]["privateKey"], "PERSISTED_PRIVATE_KEY_DO_NOT_TOUCH");

    // Disk store is completely untouched!
    assert_eq!(load(data, "ana").passkeys, vec![saved]);
}

#[test]
fn iphone_ceremony_restores_virtual_webauthn_on_cancel_attach_failure_and_ext_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path();
    let mut coord = WebAuthnCoordinator::new(data.to_path_buf(), "ana".into());
    attach_mock_proxy_extension(&mut coord, "EXT1");
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://example.com"}}
    }));

    // 1) Attach failure restores virtual WebAuthn unconditionally.
    let (tx1, mut rx1) = oneshot::channel();
    let dis1 = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx1 });
    let att1 = coord.on_cdp_message(&json!({ "id": dis1[0]["id"].as_u64().unwrap(), "result": {} }));
    let restored1 = coord.on_cdp_message(&json!({
        "id": att1[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": false, "error": "Another proxy attached" } } }
    }));
    assert!(rx1.try_recv().unwrap().is_err());
    assert!(restored1.iter().any(|m| m["method"] == "WebAuthn.enable"));
    assert!(restored1.iter().any(|m| m["method"] == "WebAuthn.addVirtualAuthenticator"));
    assert_eq!(coord.ceremony_status().state, IphoneCeremonyState::Error);

    // 2) Cancel flow detaches extension and restores virtual WebAuthn.
    let (tx2, mut rx2) = oneshot::channel();
    let dis2 = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx2 });
    let att2 = coord.on_cdp_message(&json!({ "id": dis2[0]["id"].as_u64().unwrap(), "result": {} }));
    coord.on_cdp_message(&json!({
        "id": att2[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let started2 = rx2.try_recv().unwrap().unwrap();

    // Mismatched ceremony_id is rejected without cancelling.
    let (bad_cancel_tx, mut bad_cancel_rx) = oneshot::channel();
    assert!(coord
        .on_command(CoordinatorCmd::CancelIphoneCeremony {
            ceremony_id: Some("wrong-id".into()),
            reply: bad_cancel_tx,
        })
        .is_empty());
    assert!(bad_cancel_rx.try_recv().unwrap().is_err());
    assert_eq!(coord.ceremony_status().state, IphoneCeremonyState::WaitingForRequest);

    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let det = coord.on_command(CoordinatorCmd::CancelIphoneCeremony {
        ceremony_id: Some(started2.ceremony_id),
        reply: cancel_tx,
    });
    assert_eq!(det.len(), 1);
    assert!(det[0]["params"]["expression"].as_str().unwrap().contains(".detach()"));
    let restored2 = coord.on_cdp_message(&json!({
        "id": det[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": false } } }
    }));
    assert_eq!(cancel_rx.try_recv().unwrap().unwrap(), IphoneCeremonyState::Cancelled);
    assert!(restored2.iter().any(|m| m["method"] == "WebAuthn.enable"));

    // 3) Extension service worker crash/detach mid-ceremony restores virtual WebAuthn.
    let (tx3, mut rx3) = oneshot::channel();
    let dis3 = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx3 });
    let att3 = coord.on_cdp_message(&json!({ "id": dis3[0]["id"].as_u64().unwrap(), "result": {} }));
    coord.on_cdp_message(&json!({
        "id": att3[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let _ = rx3.try_recv().unwrap().unwrap();
    let restored3 = coord.on_cdp_message(&json!({
        "method": "Target.detachedFromTarget",
        "params": { "sessionId": "EXT1" }
    }));
    assert!(restored3.iter().any(|m| m["method"] == "WebAuthn.enable"));
    assert!(restored3.iter().any(|m| m["method"] == "WebAuthn.addVirtualAuthenticator"));
    assert_eq!(coord.ceremony_status().state, IphoneCeremonyState::Error);
}

#[tokio::test]
async fn iphone_ceremony_auto_expires_on_ttl_and_restores_virtual_webauthn() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();

    let (client_tx, mut server_rx) = mpsc::unbounded_channel::<Value>();
    let (server_tx, client_rx) = mpsc::unbounded_channel::<Value>();
    let once = Arc::new(Mutex::new(Some(CdpStream {
        tx: client_tx,
        rx: client_rx,
        _guard: Box::new(()),
    })));
    let connector: CdpConnect = Arc::new(move || {
        let taken = once.lock().unwrap().take();
        Box::pin(async move {
            taken.ok_or_else(|| "one-shot test stream ended".to_string())
        })
    });

    let detach_seen = Arc::new(tokio::sync::Notify::new());
    let restored_seen = Arc::new(tokio::sync::Notify::new());
    let detach_tx = detach_seen.clone();
    let restored_tx = restored_seen.clone();

    tokio::spawn(async move {
        let mut saw_disable = false;
        while let Some(msg) = server_rx.recv().await {
            let id = msg.get("id").and_then(Value::as_u64);
            match msg.get("method").and_then(Value::as_str) {
                Some("Target.setAutoAttach") if msg.get("sessionId").is_none() => {
                    let _ = server_tx.send(json!({ "id": id, "result": {} }));
                    let _ = server_tx.send(json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "EXT1",
                            "targetInfo": {
                                "targetId": "EXT-T1",
                                "type": "service_worker",
                                "url": "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/background.js"
                            }
                        }
                    }));
                    let _ = server_tx.send(json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "S1",
                            "targetInfo": {
                                "targetId": "T1",
                                "type": "page",
                                "url": "https://idmsa.apple.com"
                            }
                        }
                    }));
                }
                Some("WebAuthn.enable") => {
                    let _ = server_tx.send(json!({ "id": id, "result": {} }));
                    if saw_disable {
                        restored_tx.notify_one();
                    }
                }
                Some("WebAuthn.addVirtualAuthenticator") => {
                    let _ = server_tx.send(json!({ "id": id, "result": { "authenticatorId": "auth-1" } }));
                }
                Some("WebAuthn.disable") => {
                    saw_disable = true;
                    let _ = server_tx.send(json!({ "id": id, "result": {} }));
                }
                Some("Runtime.evaluate") => {
                    let expr = msg.pointer("/params/expression").and_then(Value::as_str).unwrap_or("");
                    if expr.contains(".detach()") {
                        detach_tx.notify_one();
                        let _ = server_tx.send(json!({
                            "id": id,
                            "result": { "result": { "value": { "ok": true, "attached": false } } }
                        }));
                    } else {
                        let _ = server_tx.send(json!({
                            "id": id,
                            "result": { "result": { "value": { "ok": true, "attached": expr.contains(".attach()") } } }
                        }));
                    }
                }
                _ => {
                    if let Some(id) = id {
                        let _ = server_tx.send(json!({ "id": id, "result": {} }));
                    }
                }
            }
        }
    });

    let handle = spawn_authenticator(data, "ana".into(), connector);
    let mut active = handle.subscribe_active();
    tokio::time::timeout(Duration::from_secs(3), active.wait_for(|v| *v))
        .await
        .unwrap()
        .unwrap();

    // Start with a short 80ms TTL -> auto-expires without polling, detaches, and restores virtual WebAuthn.
    let started = await_start_iphone_ceremony(handle.request_start_iphone_ceremony(80).unwrap())
        .await
        .unwrap();
    assert_eq!(started.state, IphoneCeremonyState::WaitingForRequest);

    tokio::time::timeout(Duration::from_secs(3), detach_seen.notified())
        .await
        .expect("expiry must detach extension");
    tokio::time::timeout(Duration::from_secs(3), restored_seen.notified())
        .await
        .expect("expiry must restore virtual WebAuthn");

    let st = await_iphone_ceremony_status(
        handle.request_iphone_ceremony_status().unwrap(),
        IphoneCeremonyStatus::idle(),
    )
    .await;
    assert_eq!(st.state, IphoneCeremonyState::Expired);
    assert_eq!(st.ceremony_id.as_deref(), Some(started.ceremony_id.as_str()));
    drop(handle);
}

#[test]
fn non_extension_service_worker_is_immediately_detached() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = WebAuthnCoordinator::new(dir.path().to_path_buf(), "ana".into());

    // Website service worker must immediately trigger Target.detachFromTarget.
    let website_sw = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "SW-SITE-1",
            "targetInfo": {
                "targetId": "T-SW-1",
                "type": "service_worker",
                "url": "https://app.example.com/sw.js"
            }
        }
    }));
    assert_eq!(website_sw.len(), 1);
    assert_eq!(website_sw[0]["method"], "Target.detachFromTarget");
    assert!(website_sw[0].get("sessionId").is_none());
    assert_eq!(website_sw[0]["params"]["sessionId"], "SW-SITE-1");
    assert!(coord.proxy_ext_session.is_none());

    // Unrelated extension service worker with a different script path is also detached.
    let other_ext_sw = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "SW-OTHER-EXT",
            "targetInfo": {
                "targetId": "T-SW-2",
                "type": "service_worker",
                "url": "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/worker.js"
            }
        }
    }));
    assert_eq!(other_ext_sw.len(), 1);
    assert_eq!(other_ext_sw[0]["method"], "Target.detachFromTarget");
    assert_eq!(other_ext_sw[0]["params"]["sessionId"], "SW-OTHER-EXT");
    assert!(coord.proxy_ext_session.is_none());
}

#[test]
fn reconnect_with_proxy_extension_still_attached_immediately_detaches() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = WebAuthnCoordinator::new(dir.path().to_path_buf(), "ana".into());

    let msgs = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "EXT-RECONN",
            "targetInfo": {
                "targetId": "EXT-T1",
                "type": "service_worker",
                "url": "chrome-extension://abcdefghijklmnopabcdefghijklmnop/background.js"
            }
        }
    }));
    let probe_id = msgs[2]["id"].as_u64().unwrap();
    let after_probe = coord.on_cdp_message(&json!({
        "id": probe_id,
        "result": { "result": { "value": { "ok": true, "attached": true, "pendingCount": 1, "version": 1 } } }
    }));
    assert_eq!(after_probe.len(), 1);
    assert_eq!(after_probe[0]["sessionId"], "EXT-RECONN");
    assert_eq!(after_probe[0]["method"], "Runtime.evaluate");
    assert!(
        after_probe[0]["params"]["expression"]
            .as_str()
            .unwrap()
            .contains(".detach()"),
        "must detach stale extension immediately after CDP reconnect: {after_probe:?}"
    );
    assert_eq!(coord.ceremony_status().state, IphoneCeremonyState::Idle);
    assert_eq!(coord.proxy_ext_session.as_deref(), Some("EXT-RECONN"));
}

#[test]
fn probe_proxy_ext_failure_and_late_load_error_do_not_lock_up_or_kill_newer_ceremony() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = WebAuthnCoordinator::new(dir.path().to_path_buf(), "ana".into());
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://example.com"}}
    }));

    // 1) Start while extension is not attached -> enters WaitingForExtLoad.
    let (tx1, mut rx1) = oneshot::channel();
    let load_cmds = coord.on_command(CoordinatorCmd::StartIphoneCeremony {
        ttl_ms: 60_000,
        reply: tx1,
    });
    assert_eq!(load_cmds.len(), 1);
    assert_eq!(load_cmds[0]["method"], "Extensions.loadUnpacked");
    let load_id_1 = load_cmds[0]["id"].as_u64().unwrap();

    // Extension attaches, but ProbeProxyExt returns ok: false -> must fail start cleanly, clear
    // start_phase, detach the bad SW, and restore virtual WebAuthn if paused.
    coord.virtual_webauthn_paused = true;
    let ext_attach = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "EXT-BAD",
            "targetInfo": {
                "targetId": "EXT-T-BAD",
                "type": "service_worker",
                "url": "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/background.js"
            }
        }
    }));
    let probe_id_bad = ext_attach[2]["id"].as_u64().unwrap();
    let probe_fail_out = coord.on_cdp_message(&json!({
        "id": probe_id_bad,
        "result": { "result": { "value": { "ok": false, "error": "init failed" } } }
    }));
    assert!(rx1.try_recv().unwrap().is_err(), "WaitingForExtLoad must fail cleanly on ProbeProxyExt ok:false");
    assert!(coord.start_phase.is_none());
    assert!(!coord.virtual_webauthn_paused);
    assert!(probe_fail_out.iter().any(|m| m["method"] == "WebAuthn.enable"));
    assert!(probe_fail_out.iter().any(|m| m["method"] == "Target.detachFromTarget"));

    // 2) Start a NEW ceremony #2 while late LoadProxyExtension error from #1 is still in flight.
    let (tx2, mut rx2) = oneshot::channel();
    let load_cmds_2 = coord.on_command(CoordinatorCmd::StartIphoneCeremony {
        ttl_ms: 60_000,
        reply: tx2,
    });
    assert_eq!(load_cmds_2.len(), 1);
    assert_eq!(load_cmds_2[0]["method"], "Extensions.loadUnpacked");

    // Late error from ceremony #1's Extensions.loadUnpacked must NOT kill ceremony #2!
    let late_err_out = coord.on_cdp_message(&json!({
        "id": load_id_1,
        "error": { "message": "already loaded" }
    }));
    assert!(late_err_out.is_empty());
    assert!(coord.start_phase.is_some());
    assert!(rx2.try_recv().is_err(), "ceremony #2 must still be waiting");

    // Now the real extension attaches and probes ok -> ceremony #2 proceeds and succeeds.
    let ext_attach_2 = coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {
            "sessionId": "EXT-GOOD",
            "targetInfo": {
                "targetId": "EXT-T-GOOD",
                "type": "service_worker",
                "url": "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/background.js"
            }
        }
    }));
    let probe_id_good = ext_attach_2[2]["id"].as_u64().unwrap();
    let dis_cmds = coord.on_cdp_message(&json!({
        "id": probe_id_good,
        "result": { "result": { "value": { "ok": true, "attached": false, "pendingCount": 0, "version": 1 } } }
    }));
    assert_eq!(dis_cmds.len(), 1);
    assert_eq!(dis_cmds[0]["method"], "WebAuthn.disable");
    // Late error from ceremony #2's own LoadProxyExtension after advancing to DisablingVirtualAuth
    // must also be ignored because start_phase is no longer WaitingForExtLoad!
    let load_id_2 = load_cmds_2[0]["id"].as_u64().unwrap();
    assert!(coord
        .on_cdp_message(&json!({ "id": load_id_2, "error": { "message": "already loaded" } }))
        .is_empty());
    let att_cmds = coord.on_cdp_message(&json!({ "id": dis_cmds[0]["id"].as_u64().unwrap(), "result": {} }));
    coord.on_cdp_message(&json!({
        "id": att_cmds[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let started2 = rx2.try_recv().unwrap().unwrap();
    assert_eq!(started2.state, IphoneCeremonyState::WaitingForRequest);
}

#[test]
fn concurrent_cancel_coalescing_complete_conflict_and_expiry_skip() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = WebAuthnCoordinator::new(dir.path().to_path_buf(), "ana".into());
    attach_mock_proxy_extension(&mut coord, "EXT1");
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://example.com"}}
    }));

    // Start ceremony #1 and deliver a get_request.
    let (tx1, mut rx1) = oneshot::channel();
    let dis = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx1 });
    let att = coord.on_cdp_message(&json!({ "id": dis[0]["id"].as_u64().unwrap(), "result": {} }));
    coord.on_cdp_message(&json!({
        "id": att[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let started1 = rx1.try_recv().unwrap().unwrap();

    // Two concurrent CancelIphoneCeremony calls -> only ONE detach() sent; BOTH waiters succeed.
    let (c1_tx, mut c1_rx) = oneshot::channel();
    let (c2_tx, mut c2_rx) = oneshot::channel();
    let det1 = coord.on_command(CoordinatorCmd::CancelIphoneCeremony {
        ceremony_id: Some(started1.ceremony_id.clone()),
        reply: c1_tx,
    });
    assert_eq!(det1.len(), 1);
    assert!(det1[0]["params"]["expression"].as_str().unwrap().contains(".detach()"));

    // Force ceremony expiry timestamp into the past while cancel_phase is in flight -> expiry skipped.
    coord.ceremony.expires_at_ms = Some(now_ms() - 10_000);
    assert!(coord.active_ceremony_expires_at_ms().is_none());
    assert!(coord.check_ceremony_expiry().is_empty());

    let det2 = coord.on_command(CoordinatorCmd::CancelIphoneCeremony {
        ceremony_id: Some(started1.ceremony_id.clone()),
        reply: c2_tx,
    });
    assert!(det2.is_empty(), "second cancel must coalesce onto in-flight detach");
    assert!(c1_rx.try_recv().is_err(), "first waiter must NOT be dropped");

    let restored = coord.on_cdp_message(&json!({
        "id": det1[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": false } } }
    }));
    assert_eq!(c1_rx.try_recv().unwrap().unwrap(), IphoneCeremonyState::Cancelled);
    assert_eq!(c2_rx.try_recv().unwrap().unwrap(), IphoneCeremonyState::Cancelled);
    assert!(restored.iter().any(|m| m["method"] == "WebAuthn.enable"));

    // Start ceremony #2, deliver get_request, begin complete_phase -> cancel must reject cleanly
    // without racing detach() against CompleteProxyExt, and expiry must be skipped during complete.
    let (tx2, mut rx2) = oneshot::channel();
    let dis2 = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx2 });
    let att2 = coord.on_cdp_message(&json!({ "id": dis2[0]["id"].as_u64().unwrap(), "result": {} }));
    coord.on_cdp_message(&json!({
        "id": att2[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let started2 = rx2.try_recv().unwrap().unwrap();
    coord.on_cdp_message(&json!({
        "method": "Runtime.bindingCalled",
        "sessionId": "EXT1",
        "params": {
            "name": WEBAUTHN_PROXY_BINDING,
            "payload": json!({
                "event": "get_request",
                "request_id": 77,
                "kind": "get",
                "request_details_json": "{\"rpId\":\"example.com\"}",
                "origin": "https://example.com",
                "rp_id": "example.com"
            }).to_string()
        }
    }));

    let (comp_tx, mut comp_rx) = oneshot::channel();
    let comp_cmds = coord.on_command(CoordinatorCmd::CompleteIphoneCeremony {
        ceremony_id: started2.ceremony_id.clone(),
        request_id: 77,
        payload: IphoneCompletePayload::ResponseJson("{\"id\":\"ok\"}".into()),
        reply: comp_tx,
    });
    assert_eq!(comp_cmds.len(), 1);

    // Expiry is skipped while complete_phase is in flight.
    coord.ceremony.expires_at_ms = Some(now_ms() - 10_000);
    assert!(coord.active_ceremony_expires_at_ms().is_none());
    assert!(coord.check_ceremony_expiry().is_empty());

    // Cancel during complete_phase is rejected cleanly with no detach() sent.
    let (cancel_during_comp_tx, mut cancel_during_comp_rx) = oneshot::channel();
    let cancel_out = coord.on_command(CoordinatorCmd::CancelIphoneCeremony {
        ceremony_id: Some(started2.ceremony_id.clone()),
        reply: cancel_during_comp_tx,
    });
    assert!(cancel_out.is_empty(), "must not send detach() while CompleteProxyExt is in flight");
    assert!(cancel_during_comp_rx.try_recv().unwrap().is_err());

    // CompleteProxyExt finishes cleanly and restores virtual WebAuthn.
    let comp_restored = coord.on_cdp_message(&json!({
        "id": comp_cmds[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": false } } }
    }));
    assert_eq!(comp_rx.try_recv().unwrap().unwrap(), IphoneCeremonyState::Completed);
    assert!(comp_restored.iter().any(|m| m["method"] == "WebAuthn.enable"));
}

#[test]
fn out_of_order_origin_probe_cannot_overwrite_newer_get_request() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = WebAuthnCoordinator::new(dir.path().to_path_buf(), "ana".into());
    attach_mock_proxy_extension(&mut coord, "EXT1");
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://a.example.com"}}
    }));

    let (tx, mut rx) = oneshot::channel();
    let dis = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx });
    let att = coord.on_cdp_message(&json!({ "id": dis[0]["id"].as_u64().unwrap(), "result": {} }));
    coord.on_cdp_message(&json!({
        "id": att[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let started = rx.try_recv().unwrap().unwrap();

    // First get_request (id=10, empty origin) triggers origin probe batch #1.
    let probe1 = coord.on_cdp_message(&json!({
        "method": "Runtime.bindingCalled",
        "sessionId": "EXT1",
        "params": {
            "name": WEBAUTHN_PROXY_BINDING,
            "payload": json!({
                "event": "get_request",
                "request_id": 10,
                "kind": "get",
                "request_details_json": "{\"rpId\":\"old.example.com\"}",
                "origin": "",
                "rp_id": "old.example.com"
            }).to_string()
        }
    }));
    assert_eq!(probe1.len(), 1);
    let probe1_id = probe1[0]["id"].as_u64().unwrap();

    // Newer get_request (id=20, empty origin) arrives before probe1 completes -> supersedes batch #1.
    let probe2 = coord.on_cdp_message(&json!({
        "method": "Runtime.bindingCalled",
        "sessionId": "EXT1",
        "params": {
            "name": WEBAUTHN_PROXY_BINDING,
            "payload": json!({
                "event": "get_request",
                "request_id": 20,
                "kind": "get",
                "request_details_json": "{\"rpId\":\"new.example.com\"}",
                "origin": "",
                "rp_id": "new.example.com"
            }).to_string()
        }
    }));
    assert_eq!(probe2.len(), 1);
    let probe2_id = probe2[0]["id"].as_u64().unwrap();

    // Probe2 finishes first -> request_id 20 becomes active.
    coord.on_cdp_message(&json!({
        "id": probe2_id,
        "result": { "result": { "value": { "visible": true, "focused": true, "origin": "https://new.example.com" } } }
    }));
    assert_eq!(coord.ceremony_status().request.as_ref().unwrap().request_id, 20);

    // Late probe1 response arrives out of order -> must be ignored!
    coord.on_cdp_message(&json!({
        "id": probe1_id,
        "result": { "result": { "value": { "visible": true, "focused": true, "origin": "https://old.example.com" } } }
    }));
    let req = coord.ceremony_status().request.unwrap();
    assert_eq!(req.request_id, 20);
    assert_eq!(req.origin, "https://new.example.com");

    // Direct stale finalize_origin_probe_batch guard also refuses stale batch.
    coord.finalize_origin_probe_batch(OriginProbeBatch {
        ceremony_id: started.ceremony_id,
        request_seq: 1,
        request: IphoneWebAuthnRequest {
            request_id: 10,
            kind: "get".into(),
            request_details_json: "{}".into(),
            origin: "".into(),
            rp_id: "old.example.com".into(),
        },
        remaining: 0,
        candidates: vec![("S1".into(), true, true, "https://old.example.com".into())],
    });
    assert_eq!(coord.ceremony_status().request.as_ref().unwrap().request_id, 20);
}

#[tokio::test]
async fn phase_timeout_recovery_clears_stuck_phases_and_restores_virtual_webauthn() {
    // 1) Pure state-machine coordinator deadline recovery for start_phase, complete_phase, and cancel_phase.
    let dir = tempfile::tempdir().unwrap();
    let mut coord = WebAuthnCoordinator::new(dir.path().to_path_buf(), "ana".into());
    coord.set_op_timeout(Duration::from_millis(50));
    attach_mock_proxy_extension(&mut coord, "EXT1");
    coord.on_cdp_message(&json!({
        "method": "Target.attachedToTarget",
        "params": {"sessionId": "S1", "targetInfo": {"targetId": "T1", "type": "page", "url": "https://example.com"}}
    }));

    // Stuck in AttachingProxy -> deadline fires -> restores virtual WebAuthn + best-effort detach.
    let (tx_s, mut rx_s) = oneshot::channel();
    let dis = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx_s });
    let _att = coord.on_cdp_message(&json!({ "id": dis[0]["id"].as_u64().unwrap(), "result": {} }));
    let start_deadline = coord.next_phase_deadline_ms().unwrap();
    let out_s = coord.check_phase_timeouts_at(start_deadline + 1);
    assert!(rx_s.try_recv().unwrap().is_err());
    assert!(coord.start_phase.is_none());
    assert!(!coord.virtual_webauthn_paused);
    assert!(out_s.iter().any(|m| m["method"] == "WebAuthn.enable"));
    assert!(out_s.iter().any(|m| m.pointer("/params/expression").and_then(Value::as_str).is_some_and(|e| e.contains(".detach()"))));

    // Stuck in complete_phase -> deadline fires -> restores virtual WebAuthn + clears complete_phase.
    let (tx_s2, mut rx_s2) = oneshot::channel();
    let dis2 = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx_s2 });
    let att2 = coord.on_cdp_message(&json!({ "id": dis2[0]["id"].as_u64().unwrap(), "result": {} }));
    coord.on_cdp_message(&json!({
        "id": att2[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let started2 = rx_s2.try_recv().unwrap().unwrap();
    coord.on_cdp_message(&json!({
        "method": "Runtime.bindingCalled",
        "sessionId": "EXT1",
        "params": {
            "name": WEBAUTHN_PROXY_BINDING,
            "payload": json!({
                "event": "get_request",
                "request_id": 88,
                "kind": "get",
                "request_details_json": "{\"rpId\":\"example.com\"}",
                "origin": "https://example.com",
                "rp_id": "example.com"
            }).to_string()
        }
    }));
    let (tx_c, mut rx_c) = oneshot::channel();
    let _comp = coord.on_command(CoordinatorCmd::CompleteIphoneCeremony {
        ceremony_id: started2.ceremony_id,
        request_id: 88,
        payload: IphoneCompletePayload::ResponseJson("{\"id\":\"ok\"}".into()),
        reply: tx_c,
    });
    let comp_deadline = coord.next_phase_deadline_ms().unwrap();
    let out_c = coord.check_phase_timeouts_at(comp_deadline + 1);
    assert!(rx_c.try_recv().unwrap().is_err());
    assert!(coord.complete_phase.is_none());
    assert!(!coord.virtual_webauthn_paused);
    assert!(out_c.iter().any(|m| m["method"] == "WebAuthn.enable"));

    // Stuck in cancel_phase -> deadline fires -> restores virtual WebAuthn + fails cancel waiters.
    let (tx_s3, mut rx_s3) = oneshot::channel();
    let dis3 = coord.on_command(CoordinatorCmd::StartIphoneCeremony { ttl_ms: 60_000, reply: tx_s3 });
    let att3 = coord.on_cdp_message(&json!({ "id": dis3[0]["id"].as_u64().unwrap(), "result": {} }));
    coord.on_cdp_message(&json!({
        "id": att3[0]["id"].as_u64().unwrap(),
        "result": { "result": { "value": { "ok": true, "attached": true } } }
    }));
    let started3 = rx_s3.try_recv().unwrap().unwrap();
    let (tx_k, mut rx_k) = oneshot::channel();
    let _canc = coord.on_command(CoordinatorCmd::CancelIphoneCeremony {
        ceremony_id: Some(started3.ceremony_id),
        reply: tx_k,
    });
    let cancel_deadline = coord.next_phase_deadline_ms().unwrap();
    let out_k = coord.check_phase_timeouts_at(cancel_deadline + 1);
    assert!(rx_k.try_recv().unwrap().is_err());
    assert!(coord.cancel_phase.is_none());
    assert!(!coord.virtual_webauthn_paused);
    assert!(out_k.iter().any(|m| m["method"] == "WebAuthn.enable"));

    // 2) Async supervisor test: hung attach() triggers caller timeout -> AbortTimedOutTransition ->
    // coordinator clears stuck start_phase and restores virtual WebAuthn, then a new start succeeds!
    let (client_tx, mut server_rx) = mpsc::unbounded_channel::<Value>();
    let (server_tx, client_rx) = mpsc::unbounded_channel::<Value>();
    let once = Arc::new(Mutex::new(Some(CdpStream {
        tx: client_tx,
        rx: client_rx,
        _guard: Box::new(()),
    })));
    let connector: CdpConnect = Arc::new(move || {
        let taken = once.lock().unwrap().take();
        Box::pin(async move { taken.ok_or_else(|| "one-shot test stream ended".to_string()) })
    });

    let restored_after_timeout = Arc::new(tokio::sync::Notify::new());
    let restored_tx = restored_after_timeout.clone();
    tokio::spawn(async move {
        let mut attach_attempts = 0usize;
        let mut saw_disable = false;
        while let Some(msg) = server_rx.recv().await {
            let id = msg.get("id").and_then(Value::as_u64);
            match msg.get("method").and_then(Value::as_str) {
                Some("Target.setAutoAttach") if msg.get("sessionId").is_none() => {
                    let _ = server_tx.send(json!({ "id": id, "result": {} }));
                    let _ = server_tx.send(json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "EXT1",
                            "targetInfo": {
                                "targetId": "EXT-T1",
                                "type": "service_worker",
                                "url": "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/background.js"
                            }
                        }
                    }));
                    let _ = server_tx.send(json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "S1",
                            "targetInfo": {
                                "targetId": "T1",
                                "type": "page",
                                "url": "https://example.com"
                            }
                        }
                    }));
                }
                Some("WebAuthn.enable") => {
                    let _ = server_tx.send(json!({ "id": id, "result": {} }));
                    if saw_disable {
                        restored_tx.notify_one();
                    }
                }
                Some("WebAuthn.addVirtualAuthenticator") => {
                    let _ = server_tx.send(json!({ "id": id, "result": { "authenticatorId": "auth-1" } }));
                }
                Some("WebAuthn.disable") => {
                    saw_disable = true;
                    let _ = server_tx.send(json!({ "id": id, "result": {} }));
                }
                Some("Runtime.evaluate") => {
                    let expr = msg.pointer("/params/expression").and_then(Value::as_str).unwrap_or("");
                    if expr.contains(".attach()") {
                        attach_attempts += 1;
                        if attach_attempts == 1 {
                            // Intentionally hang the first attach() to simulate a stuck phase!
                            continue;
                        }
                        let _ = server_tx.send(json!({
                            "id": id,
                            "result": { "result": { "value": { "ok": true, "attached": true } } }
                        }));
                    } else {
                        let _ = server_tx.send(json!({
                            "id": id,
                            "result": { "result": { "value": { "ok": true, "attached": false } } }
                        }));
                    }
                }
                _ => {
                    if let Some(id) = id {
                        let _ = server_tx.send(json!({ "id": id, "result": {} }));
                    }
                }
            }
        }
    });

    let handle = spawn_authenticator_with_op_timeout(
        dir.path().to_path_buf(),
        "ana".into(),
        connector,
        Duration::from_secs(30),
    );
    let mut active = handle.subscribe_active();
    tokio::time::timeout(Duration::from_secs(3), active.wait_for(|v| *v))
        .await
        .unwrap()
        .unwrap();

    // Caller times out after 60ms -> notifies coordinator -> clears start_phase & restores WebAuthn!
    let err = await_start_iphone_ceremony_with_timeout(
        handle.request_start_iphone_ceremony(60_000).unwrap(),
        Duration::from_millis(60),
    )
    .await
    .unwrap_err();
    assert_eq!(err.state, IphoneCeremonyState::Error);

    tokio::time::timeout(Duration::from_secs(3), restored_after_timeout.notified())
        .await
        .expect("caller timeout must restore virtual WebAuthn");

    // A fresh ceremony can immediately start and succeed (not permanently locked up!).
    let started = await_start_iphone_ceremony_with_timeout(
        handle.request_start_iphone_ceremony(60_000).unwrap(),
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    assert_eq!(started.state, IphoneCeremonyState::WaitingForRequest);
    drop(handle);
}

/// A coordinator with two open tabs: S1 (tab 0) and S2 (tab 1).
fn two_tabs(dir: &Path) -> WebAuthnCoordinator {
    let mut coord = WebAuthnCoordinator::new(dir.to_path_buf(), "ana".into());
    for (sid, tid, url) in [("S1", "T1", "https://one.example/login"), ("S2", "T2", "https://two.example/login")] {
        coord.on_cdp_message(&json!({
            "method": "Target.attachedToTarget",
            "params": {"sessionId": sid, "targetInfo": {"targetId": tid, "type": "page", "url": url}}
        }));
    }
    coord
}

type FillAnswer = tokio::sync::oneshot::Receiver<Result<crate::browser_box::vault_fill::PasswordFillOutcome, String>>;

fn ask_fill(coord: &mut WebAuthnCoordinator, tab_index: Option<u64>) -> (Vec<Value>, FillAnswer) {
    let (reply, rx) = tokio::sync::oneshot::channel();
    let req = crate::browser_box::vault_fill::PasswordFillRequest {
        secret: Some("Invented-Secret-1".into()),
        refs: vec![],
        only_empty: false,
        tab_index,
        expected_origin: None,
    };
    (coord.on_command(CoordinatorCmd::FillPassword { req, reply }), rx)
}

fn answer_probe(coord: &mut WebAuthnCoordinator, probe: &Value, current: bool, origin: &str) -> Vec<Value> {
    coord.on_cdp_message(&json!({
        "id": probe["id"],
        "sessionId": probe["sessionId"],
        "result": {"result": {"value": {"visible": current, "focused": current, "origin": origin}}}
    }))
}

#[test]
fn fill_password_goes_to_the_active_tab_not_to_tab_zero() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = two_tabs(dir.path());
    let (probes, _rx) = ask_fill(&mut coord, None);
    assert_eq!(probes.len(), 2);
    assert!(probes.iter().all(|p| !p.to_string().contains("Invented-Secret-1")), "a probe holds no secret");
    assert!(answer_probe(&mut coord, &probes[0], false, "https://one.example").is_empty());
    let fill = answer_probe(&mut coord, &probes[1], true, "https://two.example");
    assert_eq!(fill.len(), 1);
    assert_eq!(fill[0]["sessionId"], "S2");
}

#[test]
fn fill_password_with_a_given_tab_never_waits_for_another_tab() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = two_tabs(dir.path());
    // Nothing is asked of the other tab, so one that hangs cannot hold this up.
    for (index, sid) in [(0, "S1"), (1, "S2")] {
        let (sent, _rx) = ask_fill(&mut coord, Some(index));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["sessionId"], sid);
    }
    let (sent, mut rx) = ask_fill(&mut coord, Some(9));
    assert!(sent.is_empty());
    assert!(rx.try_recv().unwrap().unwrap_err().contains("Tab index 9 does not exist"));
}

#[test]
fn fill_password_refuses_when_every_tab_says_it_is_the_current_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = two_tabs(dir.path());
    let (probes, mut rx) = ask_fill(&mut coord, None);
    // The answers come in another order than the tabs.
    assert!(answer_probe(&mut coord, &probes[1], true, "https://two.example").is_empty());
    assert!(answer_probe(&mut coord, &probes[0], true, "https://one.example").is_empty(), "nothing is filled");
    let why = rx.try_recv().unwrap().unwrap_err();
    assert!(why.contains("tab_index: 0: https://one.example, 1: https://two.example"), "{why}");
}

#[test]
fn fill_password_sends_no_secret_after_its_caller_gave_up() {
    let dir = tempfile::tempdir().unwrap();
    let mut coord = two_tabs(dir.path());
    let (probes, rx) = ask_fill(&mut coord, None);
    assert!(answer_probe(&mut coord, &probes[0], true, "https://one.example").is_empty());
    drop(rx); // The second tab hung until the time limit.
    assert!(answer_probe(&mut coord, &probes[1], false, "https://two.example").is_empty());
}

#[test]
fn an_iframe_session_stays_with_its_tab_until_it_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let mut coordinator = WebAuthnCoordinator::new(dir.path().into(), "ana".into());
    for (target_type, id, parent) in [("page", "page", Value::Null), ("iframe", "frame", json!("page")), ("iframe", "nested", json!("frame"))] {
        coordinator.on_cdp_message(&json!({"method": "Target.attachedToTarget", "sessionId": parent, "params": {
            "sessionId": id, "targetInfo": {"targetId": id, "type": target_type, "url": "about:blank"}}}));
    }
    assert_eq!(coordinator.tabs()[0].frames, ["frame", "nested"]);
    coordinator.on_cdp_message(&json!({"method": "Target.detachedFromTarget", "sessionId": "page", "params": {"sessionId": "frame"}}));
    assert!(coordinator.tabs()[0].frames.is_empty());
}
