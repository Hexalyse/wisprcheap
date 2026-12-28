//! End to end: the real sync server in-process and two desktop "devices" (config, .env, history and
//! sync state in temporary directories). Checks pairing, the first-sync merge, write-back into
//! config.yaml / .env with comments kept, dictionary and key changes both ways, echo suppression,
//! history upload / download, statistics and unpairing.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use wisprcheap::companion::{ActivityScope, Reply, Request, handle_request_at};
use wisprcheap::config::{ConfigArgs, LoadedConfig, load_config_lenient};
use wisprcheap::sync::cli::{self, Prompt};
use wisprcheap::sync::{SyncContext, SyncError, sync_once};
use wisprcheap::yaml_edit::YamlText;
use wisprcheap_server::{AppState, Config, Db, SharedState, auth, db};
use wisprcheap_sync::crypto::KdfParams;

const PASSPHRASE: &str = "correct horse battery";

struct Device {
    dir: PathBuf,
    ctx: SyncContext,
}

impl Device {
    fn new(root: &Path, name: &str, config: &str, env: &str, history: &str) -> Self {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.yaml"), config).unwrap();
        if !env.is_empty() {
            std::fs::write(dir.join(".env"), env).unwrap();
        }
        if !history.is_empty() {
            std::fs::write(dir.join("history.jsonl"), history).unwrap();
        }
        let ctx = SyncContext {
            config_args: ConfigArgs {
                config: Some(dir.join("config.yaml").to_string_lossy().into_owned()),
                isolated: true,
            },
            state_dir: dir.join("state"),
        };
        Self { dir, ctx }
    }

    fn loaded(&self) -> LoadedConfig {
        load_config_lenient(&self.ctx.config_args).unwrap().0
    }

    fn text(&self, file: &str) -> String {
        std::fs::read_to_string(self.dir.join(file)).unwrap_or_default()
    }

    fn terms(&self) -> Vec<String> {
        self.loaded()
            .dictionary
            .into_iter()
            .map(|d| d.term)
            .collect()
    }

    /// An edit made by the user in config.yaml.
    fn edit(&self, f: impl FnOnce(&mut YamlText)) {
        let mut y = YamlText::new(self.text("config.yaml"));
        f(&mut y);
        std::fs::write(self.dir.join("config.yaml"), y.as_str()).unwrap();
    }
}

#[derive(Default)]
struct Faults {
    pull_at: Option<i64>,
    push: bool,
}

async fn start_server(dir: &Path) -> (String, SharedState, Arc<Mutex<Faults>>) {
    let config = Config::for_tests(dir);
    let db = Db::open(&config.db_path()).unwrap();
    let state = AppState::new(config, db);
    let faults = Arc::new(Mutex::new(Faults::default()));
    let middleware_faults = faults.clone();
    let app = wisprcheap_server::app(state.clone()).layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let since = req
                .uri()
                .query()
                .unwrap_or("")
                .split('&')
                .find_map(|p| p.strip_prefix("since="))
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            let fail = {
                let f = middleware_faults.lock().unwrap();
                req.uri().path() == "/v1/changes"
                    && ((req.method() == "GET" && f.pull_at.is_some_and(|at| since >= at))
                        || (req.method() == "POST" && f.push))
            };
            async move {
                use axum::response::IntoResponse;
                if fail {
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(serde_json::json!({"error":"temporary","message":"injected interruption"})),
                    )
                        .into_response()
                } else {
                    next.run(req).await
                }
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (format!("http://{addr}"), state, faults)
}

fn entry(id: Option<&str>, words: u64) -> String {
    let ts = jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%S%.3fZ");
    let id = id.map(|i| format!("\"id\":\"{i}\",")).unwrap_or_default();
    format!(
        "{{\"ts\":\"{ts}\",{id}\"durationSec\":3.2,\"transcription\":{{\"provider\":\"elevenlabs\",\"model\":\"scribe_v2\",\"ms\":800,\"keyterms\":2}},\
         \"polish\":{{\"model\":\"gpt-6-sol\",\"ms\":500,\"inputTokens\":300,\"outputTokens\":20}},\"raw\":\"secret words\",\"text\":\"Secret words.\",\
         \"words\":{words},\"delivered\":\"pasted\",\"costUsd\":{{\"transcription\":0.0002,\"polish\":0.0001,\"total\":0.0003}}}}\n"
    )
}

const CONFIG_A: &str = "# device A
transcription:
  provider: elevenlabs
  elevenlabs:
    apiKey: ${WCTEST_EL}
    numbersFormat: words
    secondaryLanguages: [en, fr]
  openai:
    apiKey: ${WCTEST_OA}
polish:
  apiKey: ${WCTEST_OA}
  model: gpt-6-sol   # the model
dictionary:
  - Kubernetes
  - term: pnpm
    soundsLike: [p n p m]
translation:
  pairs:
    - { from: fr, to: en }
pricing:
  overrides:
    - { model: my-llm, inputPerM: 1, outputPerM: 2 }
";

const CONFIG_B: &str = "# device B
polish:
  model: gpt-6-luna
dictionary:
  - Bun
command:
  temperature: 0.2   # warmer
sync:
  history: download
";

fn kdf() -> KdfParams {
    // The server's minimum, to keep the test fast.
    KdfParams {
        alg: "argon2id".into(),
        m: 8192,
        t: 1,
        p: 1,
    }
}

#[test]
fn two_devices_sync_end_to_end() {
    // The conventional variables of the real environment would leak into the devices' configs.
    // SAFETY: this is the only test of this binary, and no other thread is running yet.
    unsafe {
        std::env::remove_var("ELEVENLABS_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(scenario());
}

async fn scenario() {
    let root = tempfile::tempdir().unwrap();
    let (url, state, faults) = start_server(&root.path().join("server")).await;
    let user_id = {
        let conn = state.db.lock();
        db::create_user(
            &conn,
            "alice",
            &auth::hash_password("a long enough password").unwrap(),
            true,
        )
        .unwrap()
    };
    let code = || {
        db::create_pairing_code(&state.db.lock(), &user_id, None)
            .unwrap()
            .0
    };

    let legacy = entry(None, 2);
    let with_id = entry(Some("0b8d7a5e-3c1f-4c2a-9d4e-2f1a6b7c8d9e"), 3);
    let a = Device::new(
        root.path(),
        "a",
        CONFIG_A,
        "WCTEST_EL=el-A\nWCTEST_OA=sk-A\n",
        &format!("{legacy}{with_id}"),
    );
    let b = Device::new(root.path(), "b", CONFIG_B, "", "");

    // --- A pairs first: creates the keyring and uploads its profile and history.
    let mut ask_new = |p: Prompt| {
        assert_eq!(p, Prompt::New);
        Ok(PASSPHRASE.to_string())
    };
    let report = cli::pair(
        &a.ctx,
        &url,
        &code(),
        Some("Laptop A"),
        &kdf(),
        &mut ask_new,
    )
    .await
    .unwrap();
    assert!(report.created_keyring);
    let first = report.first_sync.unwrap();
    assert!(first.first);
    assert_eq!(first.pushed.get("setting"), Some(&30), "{first:?}");
    assert_eq!(first.pushed.get("secret"), Some(&5));
    assert_eq!(first.pushed.get("dict"), Some(&2));
    assert_eq!(first.pushed.get("pair"), Some(&1));
    assert_eq!(first.pushed.get("price"), Some(&1));
    assert_eq!(first.uploaded, 2);
    let month = first.month.expect("month stats");
    assert_eq!((month.entries, month.words), (2, 5));
    let a_text = a.text("config.yaml");
    assert!(
        a_text.contains("sync:\n  server: http://127.0.0.1"),
        "{a_text}"
    );
    assert!(
        a_text.contains("  token: wcs_") && a_text.contains("  key: wck_"),
        "{a_text}"
    );
    assert!(
        a_text.starts_with(CONFIG_A),
        "user content changed:\n{a_text}"
    );
    let a_device = first.device_id.clone();

    // --- B pairs with the same passphrase: the server wins, B's own term is uploaded.
    let mut ask_existing = |p: Prompt| {
        assert!(matches!(p, Prompt::Existing { .. }));
        Ok(PASSPHRASE.to_string())
    };
    let report = cli::pair(
        &b.ctx,
        &url,
        &code(),
        Some("Desktop B"),
        &kdf(),
        &mut ask_existing,
    )
    .await
    .unwrap();
    assert!(!report.created_keyring);
    let first_b = report.first_sync.unwrap();
    assert!(first_b.first);
    assert_eq!(first_b.pushed.get("dict"), Some(&1), "{first_b:?}"); // Bun
    let lb = b.loaded();
    assert_eq!(lb.config.polish.model, "gpt-6-sol");
    assert_eq!(
        lb.config.command.temperature, None,
        "inherit removes the key"
    );
    assert_eq!(b.terms(), vec!["Bun", "Kubernetes", "pnpm"]);
    assert_eq!(lb.dictionary[2].sounds_like, vec!["p n p m"]);
    assert_eq!(
        lb.translation_pairs
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        vec!["fr>en"]
    );
    assert_eq!(lb.config.pricing.overrides.len(), 1);
    assert_eq!(lb.config.pricing.overrides[0].model, "my-llm");
    assert_eq!(
        lb.config.transcription.elevenlabs.api_key.as_deref(),
        Some("el-A")
    );
    assert_eq!(
        lb.config.transcription.elevenlabs.numbers_format,
        wisprcheap::config::NumbersFormat::Words
    );
    assert_eq!(
        lb.config.transcription.elevenlabs.secondary_languages,
        vec!["en", "fr"]
    );
    assert_eq!(
        lb.config.transcription.openai.api_key.as_deref(),
        Some("sk-A")
    );
    assert_eq!(lb.config.polish.api_key.as_deref(), Some("sk-A"));
    let b_text = b.text("config.yaml");
    assert!(b_text.starts_with("# device B\n"), "{b_text}");
    assert!(
        b.text(".env").contains("ELEVENLABS_API_KEY=el-A"),
        "{}",
        b.text(".env")
    );
    assert!(
        std::fs::read_dir(&b.dir).unwrap().flatten().any(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with("config.yaml.bak-")),
        "first sync keeps a backup"
    );
    // History download: A's two entries, marked with A's device.
    let b_history = b.text("history.jsonl");
    assert_eq!(b_history.lines().count(), 2, "{b_history}");
    assert!(b_history.lines().all(|l| l.contains(&a_device)));
    assert!(b_history.contains("Secret words."));
    assert_eq!(first_b.month.as_ref().map(|m| m.entries), Some(2));
    assert_eq!(first_b.devices, 2);

    // --- A gets B's term; its own comments stay.
    let again = sync_once(&a.ctx).await.unwrap();
    assert!(!again.first);
    assert_eq!(a.terms(), vec!["Kubernetes", "pnpm", "Bun"]);
    assert!(
        a.text("config.yaml")
            .contains("  model: gpt-6-sol   # the model\n")
    );

    // --- Nothing changed: nothing is sent back (echo suppression).
    let idle_b = sync_once(&b.ctx).await.unwrap();
    assert!(
        idle_b.pushed.is_empty() && idle_b.applied.is_empty(),
        "{idle_b:?}"
    );
    let idle_a = sync_once(&a.ctx).await.unwrap();
    assert!(
        idle_a.pushed.is_empty() && idle_a.applied.is_empty(),
        "{idle_a:?}"
    );

    // --- Edits on B (remove a term, change a setting) reach A.
    b.edit(|y| {
        y.list_remove(&["dictionary"], &|v| {
            v.get("term").and_then(|t| t.as_str()) == Some("pnpm")
        })
        .unwrap();
        y.set(
            &["polish", "model"],
            &yaml_serde::Value::String("gpt-5-mini".into()),
        )
        .unwrap();
    });
    let pushed = sync_once(&b.ctx).await.unwrap();
    assert_eq!(pushed.pushed.get("dict"), Some(&1));
    assert_eq!(pushed.pushed.get("setting"), Some(&1));
    let got = sync_once(&a.ctx).await.unwrap();
    assert_eq!(got.applied.get("dict"), Some(&1));
    assert_eq!(a.terms(), vec!["Kubernetes", "Bun"]);
    assert_eq!(a.loaded().config.polish.model, "gpt-5-mini");
    assert!(
        a.text("config.yaml")
            .contains("  model: gpt-5-mini   # the model\n")
    );

    // --- A new key on A (in its .env) reaches B's .env.
    std::fs::write(a.dir.join(".env"), "WCTEST_EL=el-A\nWCTEST_OA=sk-A2\n").unwrap();
    let sent = sync_once(&a.ctx).await.unwrap();
    assert_eq!(sent.pushed.get("secret"), Some(&1), "{sent:?}"); // openai; cleanup stays "same as OpenAI"
    sync_once(&b.ctx).await.unwrap();
    let lb = b.loaded();
    assert_eq!(
        lb.config.transcription.openai.api_key.as_deref(),
        Some("sk-A2")
    );
    assert_eq!(lb.config.polish.api_key.as_deref(), Some("sk-A2"));
    let idle_b = sync_once(&b.ctx).await.unwrap();
    assert!(idle_b.pushed.is_empty(), "{idle_b:?}");

    // --- A different cleanup key on B gets a variable of its own on A (OPENAI key unchanged).
    std::fs::write(
        b.dir.join(".env"),
        format!("{}GROQ=gsk-B\n", b.text(".env")),
    )
    .unwrap();
    b.edit(|y| {
        y.set(
            &["polish", "apiKey"],
            &yaml_serde::Value::String("${GROQ}".into()),
        )
        .unwrap()
    });
    sync_once(&b.ctx).await.unwrap();
    sync_once(&a.ctx).await.unwrap();
    let la = a.loaded();
    assert_eq!(la.config.polish.api_key.as_deref(), Some("gsk-B"));
    assert_eq!(
        la.config.transcription.openai.api_key.as_deref(),
        Some("sk-A2")
    );
    let idle_a = sync_once(&a.ctx).await.unwrap();
    assert!(idle_a.pushed.is_empty(), "{idle_a:?}");

    // --- History recorded on B after pairing is uploaded once.
    let b_device = first_b.device_id.clone();
    let mut new_entry = entry(Some("5f0c2a8e-1b3d-4e6f-8a9b-0c1d2e3f4a5b"), 4);
    new_entry = new_entry.replacen("{", &format!("{{\"device\":\"{b_device}\","), 1);
    // Android's delivery method must also be accepted by desktop history/statistics.
    new_entry = new_entry.replace("\"delivered\":\"pasted\"", "\"delivered\":\"inserted\"");
    let mut hist = b.text("history.jsonl");
    hist.push_str(&new_entry);
    std::fs::write(b.dir.join("history.jsonl"), hist).unwrap();
    let up = sync_once(&b.ctx).await.unwrap();
    assert_eq!(up.uploaded, 1);
    assert_eq!(up.month.as_ref().map(|m| m.entries), Some(3));
    let up = sync_once(&b.ctx).await.unwrap();
    assert_eq!(up.uploaded, 0);

    // --- Companion reads account history automatically, including on upload-only A.
    // An unsynced local entry is included, and legacy/uploaded/downloaded copies aren't counted twice.
    let pending = entry(Some("d7c54367-e3fb-4eb4-8422-0fda8cac39ef"), 6);
    std::fs::write(
        a.dir.join("history.jsonl"),
        format!("{}{pending}", a.text("history.jsonl")),
    )
    .unwrap();
    for (device, current_count, current_words) in [(&a, 3, 11), (&b, 1, 4)] {
        let before_history = device.text("history.jsonl");
        let before_config = device.text("config.yaml");
        let before_state = std::fs::read(device.ctx.state_dir.join("state.json")).unwrap();
        for scope in [ActivityScope::CurrentDevice, ActivityScope::AllDevices] {
            let reply = handle_request_at(
                device.ctx.config_args.clone(),
                Request::Activity {
                    query: String::new(),
                    errors_only: false,
                    days: Some(7),
                    scope,
                },
                device.ctx.state_dir.clone(),
            )
            .await;
            let Reply::Activity(data) = reply else {
                panic!("{reply:?}");
            };
            let expected = if scope == ActivityScope::CurrentDevice {
                (current_count, current_words)
            } else if std::ptr::eq(device, &a) {
                (4, 15)
            } else {
                (3, 9)
            };
            assert_eq!((data.totals.recordings, data.totals.words), expected);
            let expected_cost = if scope == ActivityScope::CurrentDevice {
                current_count
            } else {
                expected.0
            } as f64
                * 0.0003;
            assert!((data.totals.total_usd - expected_cost).abs() < 1e-10);
            assert_eq!(data.scope, scope);
            assert_eq!(
                data.daily.iter().map(|day| day.count).sum::<usize>(),
                expected.0
            );
        }
        assert_eq!(device.text("history.jsonl"), before_history);
        assert_eq!(device.text("config.yaml"), before_config);
        assert_eq!(
            std::fs::read(device.ctx.state_dir.join("state.json")).unwrap(),
            before_state
        );
    }

    // Searching all devices decrypts here, and finds recordings of both computers. Errors only: none.
    for (query, errors_only, expected) in [
        ("", false, 4),
        ("ZZZ", false, 0),
        ("", true, 0),
        ("scribe", false, 4),
    ] {
        let request = Request::Activity {
            query: query.into(),
            errors_only,
            days: None,
            scope: ActivityScope::AllDevices,
        };
        let reply =
            handle_request_at(a.ctx.config_args.clone(), request, a.ctx.state_dir.clone()).await;
        let Reply::Activity(data) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!((data.matches, data.entries.len()), (expected, expected));
        assert_eq!(data.totals.recordings, 4);
        assert!(!data.source.contains("Update the sync server"));
        assert!(data.entries.is_sorted_by(|a, b| a.ts >= b.ts));
    }

    // The server must add up exactly like this computer does before it uploads the same recordings.
    let activity = async || {
        let request = Request::Activity {
            query: String::new(),
            errors_only: false,
            days: None,
            scope: ActivityScope::AllDevices,
        };
        match handle_request_at(a.ctx.config_args.clone(), request, a.ctx.state_dir.clone()).await {
            Reply::Activity(data) => data,
            reply => panic!("{reply:?}"),
        }
    };
    let costs = "\"costUsd\":{\"transcription\":0.0002,\"polish\":0.0001,\"total\":0.0003}";
    let failed_costs = "\"costUsd\":{\"transcription\":null,\"polish\":null,\"total\":null}";
    let stt_costs = "\"costUsd\":{\"transcription\":0.0002,\"polish\":null,\"total\":null}";
    let polish =
        "\"polish\":{\"model\":\"gpt-6-sol\",\"ms\":500,\"inputTokens\":300,\"outputTokens\":20}";
    let failed_polish = "\"polish\":{\"model\":\"gpt-6-sol\",\"ms\":500,\"inputTokens\":0,\"outputTokens\":0,\"error\":\"HTTP 500\"}";
    let mode = |e: String| e.replacen('{', "{\"mode\":\"command\",", 1);
    let error = |e: String| e.replacen('{', "{\"error\":\"HTTP 500\",", 1);
    let new = |words| entry(Some(&uuid::Uuid::new_v4().to_string()), words);
    let mixed = [
        mode(new(7)),
        // Failed transcription, failed command, failed cleanup, nothing said, retry, unknown price
        error(
            new(0)
                .replace(costs, failed_costs)
                .replace(polish, "\"polish\":null"),
        ),
        error(mode(
            new(0)
                .replace(costs, stt_costs)
                .replace(polish, failed_polish),
        )),
        new(5)
            .replace(costs, stt_costs)
            .replace(polish, failed_polish),
        new(0)
            .replace(costs, stt_costs)
            .replace(polish, "\"polish\":null"),
        new(8).replacen('{', "{\"retry\":true,", 1),
        new(9)
            .replace(costs, stt_costs)
            .replace("gpt-6-sol", "my-model"),
    ];
    std::fs::write(
        a.dir.join("history.jsonl"),
        a.text("history.jsonl") + &mixed.concat(),
    )
    .unwrap();
    let local = activity().await;
    assert!(sync_once(&a.ctx).await.unwrap().uploaded >= mixed.len());
    let server = activity().await;
    assert_eq!((local.totals.failures, local.totals.fallbacks), (2, 1));
    let same = |a: f64, b: f64| assert!((a - b).abs() < 1e-9, "{local:#?}\n{server:#?}");
    let numbers = |totals| serde_json::to_value(totals).unwrap();
    let (l, s) = (numbers(&local.totals), numbers(&server.totals));
    for (name, value) in l.as_object().unwrap() {
        same(value.as_f64().unwrap(), s[name].as_f64().unwrap());
    }
    for (l, s) in [
        (&local.daily, &server.daily),
        (&local.months, &server.months),
        (&local.models, &server.models),
    ] {
        assert_eq!(l.len(), s.len());
        for (l, s) in l.iter().zip(s) {
            assert_eq!((&l.label, l.words, l.count), (&s.label, s.words, s.count));
            same(l.usd, s.usd);
        }
    }

    // A key mismatch must produce an error, never local totals labelled as all-device totals.
    let original_key = a.loaded().config.sync.key;
    a.edit(|y| {
        y.set(
            &["sync", "key"],
            &yaml_serde::Value::String(wisprcheap_sync::crypto::DataKey::generate().export()),
        )
        .unwrap()
    });
    let reply = handle_request_at(
        a.ctx.config_args.clone(),
        Request::Activity {
            query: String::new(),
            errors_only: false,
            days: None,
            scope: ActivityScope::AllDevices,
        },
        a.ctx.state_dir.clone(),
    )
    .await;
    assert!(
        matches!(reply, Reply::Error(ref message) if message.contains("unlock")),
        "{reply:?}"
    );
    a.edit(|y| {
        y.set(&["sync", "key"], &yaml_serde::Value::String(original_key))
            .unwrap()
    });

    // --- Interrupt page two: the first page's config changes must survive the advanced cursor.
    sync_once(&b.ctx).await.unwrap();
    let base: i64 = state
        .db
        .lock()
        .query_row("SELECT MAX(seq) FROM records", [], |r| r.get(0))
        .unwrap();
    let la = a.loaded();
    let key = wisprcheap_sync::crypto::DataKey::import(&la.config.sync.key).unwrap();
    let client = wisprcheap::sync::client::Client::new(&url, &la.config.sync.token);
    let ms = jiff::Timestamp::now().as_millisecond() as u64 + 1000;
    let changes: Vec<_> = (0..501)
        .map(|i| {
            let id = if i == 0 {
                "polish.model".into()
            } else {
                format!("unused-{i}")
            };
            wisprcheap_sync::protocol::Change {
                kind: "setting".into(),
                payload: Some(key.encrypt_record(
                    &user_id,
                    "setting",
                    &id,
                    &serde_json::json!("recovered-model"),
                )),
                id,
                hlc: format!("{ms:013}-{i:04x}-{a_device}"),
                seq: None,
                deleted: false,
                device: None,
                stats: None,
            }
        })
        .collect();
    client.push(&changes[..500]).await.unwrap();
    client.push(&changes[500..]).await.unwrap();
    faults.lock().unwrap().pull_at = Some(base + 500);
    assert!(matches!(sync_once(&b.ctx).await, Err(SyncError::Server(_))));
    let staged = wisprcheap::sync::state::SyncState::load(&b.ctx.state_dir);
    assert!(staged.pending.iter().any(|c| c.id == "polish.model"));
    assert_eq!(staged.cursor, base + 500);
    faults.lock().unwrap().pull_at = None;
    sync_once(&b.ctx).await.unwrap();
    assert_eq!(b.loaded().config.polish.model, "recovered-model");
    assert!(
        wisprcheap::sync::state::SyncState::load(&b.ctx.state_dir)
            .pending
            .is_empty()
    );

    // --- A history write failure keeps the encrypted inbox for the next run.
    let remote_id = "1931e3be-7742-4de0-9bf2-5efbd265f244";
    let remote = entry(Some(remote_id), 7);
    std::fs::write(
        a.dir.join("history.jsonl"),
        format!("{}{remote}", a.text("history.jsonl")),
    )
    .unwrap();
    sync_once(&a.ctx).await.unwrap();
    std::fs::rename(
        b.dir.join("history.jsonl"),
        b.dir.join("saved-history.jsonl"),
    )
    .unwrap();
    std::fs::create_dir(b.dir.join("history.jsonl")).unwrap();
    assert!(matches!(sync_once(&b.ctx).await, Err(SyncError::Local(_))));
    assert!(
        wisprcheap::sync::state::SyncState::load(&b.ctx.state_dir)
            .history_inbox
            .iter()
            .any(|c| c.id == remote_id)
    );
    std::fs::remove_dir(b.dir.join("history.jsonl")).unwrap();
    std::fs::rename(
        b.dir.join("saved-history.jsonl"),
        b.dir.join("history.jsonl"),
    )
    .unwrap();
    b.edit(|y| {
        y.set(
            &["polish", "model"],
            &yaml_serde::Value::String("after-recovery".into()),
        )
        .unwrap()
    });
    faults.lock().unwrap().push = true;
    assert!(matches!(sync_once(&b.ctx).await, Err(SyncError::Server(_))));
    assert_eq!(b.text("history.jsonl").matches(remote_id).count(), 1);
    faults.lock().unwrap().push = false;
    sync_once(&b.ctx).await.unwrap();
    assert_eq!(b.text("history.jsonl").matches(remote_id).count(), 1);
    assert!(
        wisprcheap::sync::state::SyncState::load(&b.ctx.state_dir)
            .history_inbox
            .is_empty()
    );

    // --- An unreadable record remains pending without claiming a successful cycle or echoing local data.
    let previous_success = "2000-01-01T00:00:00Z";
    let mut staged = wisprcheap::sync::state::SyncState::load(&b.ctx.state_dir);
    staged.last_sync = Some(previous_success.into());
    staged.save(&b.ctx.state_dir).unwrap();
    let mut unreadable = changes[0].clone();
    unreadable.hlc = format!("{:013}-0000-{a_device}", ms + 2000);
    unreadable.payload = Some(wisprcheap_sync::crypto::DataKey::generate().encrypt_record(
        &user_id,
        "setting",
        "polish.model",
        &serde_json::json!("repaired"),
    ));
    client.push(&[unreadable.clone()]).await.unwrap();
    let waiting = sync_once(&b.ctx).await.unwrap();
    assert_eq!(waiting.pending, 1);
    assert!(waiting.summary().contains("waiting to sync"));
    let staged = wisprcheap::sync::state::SyncState::load(&b.ctx.state_dir);
    assert_eq!(staged.last_sync.as_deref(), Some(previous_success));
    assert!(staged.outbox.iter().all(|c| c.id != "polish.model"));
    unreadable.hlc = format!("{:013}-0000-{a_device}", ms + 2001);
    unreadable.payload = Some(key.encrypt_record(
        &user_id,
        "setting",
        "polish.model",
        &serde_json::json!("repaired"),
    ));
    client.push(&[unreadable]).await.unwrap();
    assert_eq!(sync_once(&b.ctx).await.unwrap().pending, 0);
    assert_eq!(b.loaded().config.polish.model, "repaired");
    assert_ne!(
        wisprcheap::sync::state::SyncState::load(&b.ctx.state_dir)
            .last_sync
            .as_deref(),
        Some(previous_success)
    );

    // --- Temporary clock skew keeps both profile and history pending and recovers once the clock is fixed.
    let skew_entry_id = "c2c4d9f1-8a3b-4c6e-9f1a-3b5c7d9e1f2a";
    let mut skew_entry = entry(Some(skew_entry_id), 8);
    skew_entry = skew_entry.replacen(
        "{",
        "{\"audioFile\":\"C:/Users/alice/recordings/failed.wav\",",
        1,
    );
    std::fs::write(
        a.dir.join("history.jsonl"),
        format!("{}{skew_entry}", a.text("history.jsonl")),
    )
    .unwrap();
    a.edit(|y| {
        y.set(
            &["polish", "model"],
            &yaml_serde::Value::String("skew-recovered".into()),
        )
        .unwrap()
    });
    let removed = a.text("config.yaml");
    a.edit(|y| {
        assert!(y.as_str().contains("Kubernetes"));
        let kept: Vec<_> = a
            .terms()
            .into_iter()
            .filter(|t| t != "Kubernetes")
            .collect();
        y.set(&["dictionary"], &yaml_serde::to_value(kept).unwrap())
            .unwrap()
    });
    assert_ne!(a.text("config.yaml"), removed);
    assert_eq!(a.terms(), ["Bun"]);
    let fast_ms = || jiff::Timestamp::now().as_millisecond() as u64 + 3_600_000;
    let skewed = wisprcheap::sync::engine::sync_once_with_clock(&a.ctx, &fast_ms)
        .await
        .unwrap();
    assert_eq!(skewed.uploaded, 0);
    assert!(
        skewed.pending >= 3,
        "the setting, the deletion and history must stay pending: {skewed:?}"
    );
    let recovered = sync_once(&a.ctx).await.unwrap();
    assert_eq!(recovered.pending, 0, "{recovered:?}");
    assert_eq!(recovered.uploaded, 1);
    assert_eq!(recovered.pushed.get("setting"), Some(&1));
    // Re-syncing uploads the entry exactly once (no duplicates).
    let repeat = sync_once(&a.ctx).await.unwrap();
    assert_eq!(repeat.uploaded, 0);
    assert_eq!(repeat.pending, 0);
    // B receives the setting and the history entry without the originating device's audioFile path.
    sync_once(&b.ctx).await.unwrap();
    assert_eq!(b.loaded().config.polish.model, "skew-recovered");
    assert_eq!(b.terms(), ["Bun"], "the deletion must not be lost");
    let b_hist = b.text("history.jsonl");
    assert_eq!(b_hist.matches(skew_entry_id).count(), 1);
    assert!(
        !b_hist.contains("audioFile"),
        "audioFile must be stripped from synced history:\n{b_hist}"
    );

    // --- Unpairing B: the token is revoked and removed, the data stays.
    cli::unpair(&b.ctx).await.unwrap();
    let b_text = b.text("config.yaml");
    assert!(
        !b_text.contains("token:") && !b_text.contains("key: wck_"),
        "{b_text}"
    );
    assert!(matches!(sync_once(&b.ctx).await, Err(SyncError::Disabled)));
    assert_eq!(b.terms(), vec!["Bun"]);
    if std::env::var("WCTEST_SHOW").is_ok() {
        for (name, d) in [("A", &a), ("B", &b)] {
            println!(
                "===== {name} config.yaml\n{}===== {name} .env\n{}",
                d.text("config.yaml"),
                d.text(".env")
            );
        }
    }
}
