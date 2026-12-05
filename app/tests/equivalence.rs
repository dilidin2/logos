//! Equivalence tests ("diff" step, ADR-008): replay the cases recorded
//! from the Python original (`tests/reference/cases/*.jsonl`, produced by
//! `tests/reference/record_cases.py`) against the Rust port.
//!
//! A mismatch is a bug in the port, never in the cases.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::Value as J;

fn cases_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/reference/cases")
}

fn load_cases(name: &str) -> Vec<J> {
    let path = cases_dir().join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Convert a serde_yaml::Value (config args) to a JSON value for comparison.
fn yaml_to_json(v: &serde_yaml::Value) -> J {
    match v {
        serde_yaml::Value::Null => J::Null,
        serde_yaml::Value::Bool(b) => J::Bool(*b),
        serde_yaml::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                J::from(i)
            } else if let Some(u) = n.as_u64() {
                J::from(u)
            } else {
                J::from(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_yaml::Value::String(s) => J::String(s.clone()),
        serde_yaml::Value::Sequence(items) => J::Array(items.iter().map(yaml_to_json).collect()),
        serde_yaml::Value::Mapping(m) => J::Object(
            m.iter()
                .map(|(k, val)| {
                    (
                        yaml_to_json(k).as_str().unwrap().to_string(),
                        yaml_to_json(val),
                    )
                })
                .collect(),
        ),
        // YAML tags don't appear in the recorded cases.
        serde_yaml::Value::Tagged(_) => J::Null,
    }
}

// ---------------------------------------------------------------------------
// config
// ---------------------------------------------------------------------------

#[test]
fn config_cases() {
    for case in load_cases("cases_config.jsonl") {
        let name = case["case"].as_str().unwrap();
        let expected = &case["expected"];
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("models")).unwrap();
        std::fs::write(tmp.path().join("models/fake.gguf"), b"fake").unwrap();

        // The XDG data directory plays the role the original's CWD played:
        // relative model_path values resolve against it.
        let data_dir = tmp.path();

        let result = if case["yaml"].is_null() {
            logos::config::load_config(&tmp.path().join("nope.yaml"), data_dir)
        } else {
            let path = tmp.path().join(
                case.get("file")
                    .and_then(|f| f.as_str())
                    .unwrap_or("config.yaml"),
            );
            std::fs::write(&path, case["yaml"].as_str().unwrap()).unwrap();
            logos::config::load_config(&path, data_dir)
        };

        match result {
            Ok(cfg) => {
                assert!(expected["error"].is_null(), "case {name}: unexpected error");
                compare_config(&cfg, &expected["ok"]);
            }
            Err(e) => {
                let want_raw = expected["error"].as_str().unwrap().to_string();
                if want_raw.starts_with("CRASH") || name == "missing_file" {
                    // Documented divergences (ADR-006/ADR-008): the original
                    // crashes with a TypeError on CRASH inputs; its
                    // missing-file message references the repo-relative
                    // example path, which does not exist in the XDG layout.
                    // Any error passes; the exact message is not part of
                    // the contract.
                    let _ = e;
                    continue;
                }
                let want = want_raw.replace("@TMP@", tmp.path().to_str().unwrap());
                assert_eq!(e.to_string(), want, "case {name}");
            }
        }
    }
}

fn compare_config(cfg: &logos::config::Config, ok: &J) {
    assert_eq!(cfg.model_path, ok["asr"]["model_path"].as_str().unwrap());
    assert_eq!(cfg.language, ok["asr"]["language"].as_str().unwrap());
    assert_eq!(
        cfg.chunk_size_ms,
        ok["asr"]["chunk_size_ms"].as_u64().unwrap() as u32
    );
    assert_eq!(cfg.device, ok["audio"]["device"].as_str().unwrap());
    assert_eq!(
        cfg.sample_rate,
        ok["audio"]["sample_rate"].as_u64().unwrap() as u32
    );
    assert_eq!(cfg.host, ok["overlay"]["host"].as_str().unwrap());
    assert_eq!(cfg.port, ok["overlay"]["port"].as_u64().unwrap() as u16);
    assert_eq!(
        cfg.window_size,
        ok["overlay"]["window_size"].as_u64().unwrap() as usize
    );
    assert_eq!(
        cfg.font_family,
        ok["overlay"]["font_family"].as_str().unwrap()
    );
    assert_eq!(
        cfg.font_size_px,
        ok["overlay"]["font_size_px"].as_u64().unwrap() as u32
    );
    assert_eq!(cfg.color, ok["overlay"]["color"].as_str().unwrap());
    assert_eq!(
        cfg.highlight_color,
        ok["overlay"]["highlight_color"].as_str().unwrap()
    );
    assert_eq!(cfg.dim_step, ok["overlay"]["dim_step"].as_f64().unwrap());
    assert_eq!(
        cfg.hide_after_seconds,
        ok["overlay"]["hide_after_seconds"].as_f64().unwrap()
    );
    assert_eq!(
        cfg.show_keyword_triggers,
        ok["overlay"]["show_keyword_triggers"].as_bool().unwrap()
    );
    assert_eq!(
        cfg.cooldown_seconds,
        ok["keywords"]["cooldown_seconds"].as_f64().unwrap()
    );
    let triggers = &ok["keywords"]["triggers"];
    assert_eq!(cfg.triggers.len(), triggers.as_array().unwrap().len());
    for (i, t) in cfg.triggers.iter().enumerate() {
        assert_eq!(t.trigger, triggers[i]["trigger"].as_str().unwrap());
        assert_eq!(t.action, triggers[i]["action"].as_str().unwrap());
        let want_args = triggers[i].get("args").cloned();
        let got_args = t.args.as_ref().map(yaml_to_json);
        assert_eq!(got_args, want_args, "trigger {i} args");
    }
}

// ---------------------------------------------------------------------------
// wordstream
// ---------------------------------------------------------------------------

#[test]
fn wordstream_cases() {
    for case in load_cases("cases_wordstream.jsonl") {
        let name = case["case"].as_str().unwrap();
        let window_size = case["window_size"].as_u64().unwrap() as usize;
        let history_size = case["history_size"].as_u64().unwrap() as usize;
        let emitted: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let emitted_cb = emitted.clone();
        let mut ws = logos::wordstream::WordStream::with_history(
            window_size,
            Some(Box::new(move |e: &logos::wordstream::WordEvent| {
                emitted_cb
                    .lock()
                    .unwrap()
                    .push(format!("{}|{}|{}", e.text, e.index, e.is_final));
            })),
            history_size,
        );

        let snapshots = case["expected"].as_array().unwrap();
        for (i, op) in case["ops"].as_array().unwrap().iter().enumerate() {
            match op[0].as_str().unwrap() {
                "add_word" => {
                    let is_final = op.get(2).and_then(|v| v.as_bool()).unwrap_or(false);
                    ws.add_word(op[1].as_str().unwrap(), is_final);
                }
                "mark_final" => {
                    let _ = ws.mark_final(op[1].as_u64().unwrap());
                }
                other => panic!("unknown op {other}"),
            }
            let snap = &snapshots[i];
            let want_window: Vec<String> = snap["window"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| format!("{}|{}|{}", e[0].as_str().unwrap(), e[1], e[2]))
                .collect();
            let got_window: Vec<String> = ws
                .window()
                .iter()
                .map(|e| format!("{}|{}|{}", e.text, e.index, e.is_final))
                .collect();
            assert_eq!(got_window, want_window, "case {name} op {i} window");
            assert_eq!(
                ws.window_text(),
                snap["window_text"].as_str().unwrap(),
                "case {name} op {i} window_text"
            );
            assert_eq!(
                ws.finalized_window_text(),
                snap["finalized_window_text"].as_str().unwrap(),
                "case {name} op {i} finalized_window_text"
            );
            assert_eq!(
                ws.total_words,
                snap["total_words"].as_u64().unwrap(),
                "case {name} op {i} total_words"
            );
            let want_emitted: Vec<String> = snap["emitted"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| format!("{}|{}|{}", e[0].as_str().unwrap(), e[1], e[2]))
                .collect();
            assert_eq!(
                *emitted.lock().unwrap(),
                want_emitted,
                "case {name} op {i} emitted events"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// keywords
// ---------------------------------------------------------------------------

#[test]
fn normalize_cases() {
    for case in load_cases("cases_keywords_normalize.jsonl") {
        let name = case["case"].as_str().unwrap();
        let got = logos::keywords::normalize(case["text"].as_str().unwrap());
        assert_eq!(got, case["expected"].as_str().unwrap(), "case {name}");
    }
}

#[test]
fn matching_cases() {
    for case in load_cases("cases_keywords_match.jsonl") {
        let name = case["case"].as_str().unwrap();
        let triggers: Vec<logos::keywords::Trigger> = case["triggers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                let raw = t["trigger"].as_str().unwrap().to_string();
                logos::keywords::Trigger {
                    normalized: logos::keywords::normalize(&raw),
                    raw,
                    action: t["action"].as_str().unwrap().to_string(),
                    args: t
                        .get("args")
                        .map(|a| serde_yaml::to_value(a.clone()).unwrap()),
                }
            })
            .collect();
        let cooldown = case["cooldown"].as_f64().unwrap();
        // The reference cases exercise the original exact-match behavior
        // (fuzzy_distance = 0); ADR-009 fuzzy matching is covered by the
        // unit tests in keywords.rs.
        let mut engine = logos::keywords::KeywordEngine::new(triggers, cooldown, true, 0);

        let compare_dispatched = |dispatched: &J, fired: &[logos::keywords::FiredTrigger]| {
            // The Python original dispatches `trigger["args"]` which is
            // `t.get("args") or {}` — an empty dict when args are absent.
            let want: Vec<String> = dispatched
                .as_array()
                .unwrap()
                .iter()
                .map(|d| {
                    format!(
                        "{}|{}|{}",
                        d[0].as_str().unwrap(),
                        d[1].as_str().unwrap(),
                        serde_json::to_string(&d[2]).unwrap()
                    )
                })
                .collect();
            let got: Vec<String> = fired
                .iter()
                .map(|f| {
                    let args = match &f.args {
                        Some(a) => serde_json::to_string(&yaml_to_json(a)).unwrap(),
                        None => "{}".into(),
                    };
                    format!("{}|{}|{args}", f.plugin, f.action_name)
                })
                .collect();
            assert_eq!(got, want, "case {name} dispatched");
        };

        if case.get("steps").is_some() {
            // cooldown_sequence: one check per step at the recorded times.
            // The recorded "dispatched" lists are cumulative (the harness
            // appends to one list), so compare cumulatively.
            let mut cumulative: Vec<logos::keywords::FiredTrigger> = Vec::new();
            for step in case["steps"].as_array().unwrap() {
                let fired = engine.check(
                    step["text"].as_str().unwrap(),
                    step["now"].as_f64().unwrap(),
                );
                cumulative.extend(fired);
                compare_dispatched(&step["dispatched"], &cumulative);
            }
        } else {
            let fired = engine.check(case["text"].as_str().unwrap(), 0.0);
            compare_dispatched(&case["dispatched"], &fired);
        }
    }
}
