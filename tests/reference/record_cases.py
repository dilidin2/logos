"""Characterization harness for the logos Rust port (milestone 1).

Imports the Python original from ~/logos/ and records its exact behavior
on a battery of inputs (valid + invalid + semantic traps). The Rust
integration tests replay the same cases and must match (ADR-008).

Run from anywhere:
    /home/matteo/logos/.venv/bin/python record_cases.py

Outputs JSONL files into cases/ next to this script.
"""

import asyncio
import json
import os
import shutil
import sys
import tempfile
import time
from pathlib import Path

LOGOS_DIR = "/home/matteo/logos"
sys.path.insert(0, LOGOS_DIR)
os.chdir(LOGOS_DIR)  # so `core.*` imports and CWD-relative paths work

from core.config import ConfigError, load_config  # noqa: E402
from core.keywords import KeywordEngine, _normalize  # noqa: E402
from core.wordstream import WordStream  # noqa: E402

OUT_DIR = Path(__file__).parent / "cases"
OUT_DIR.mkdir(exist_ok=True)

# ---------------------------------------------------------------------------
# config cases
# ---------------------------------------------------------------------------

VALID_BASE = {
    "asr": {
        "model_path": "models/fake.gguf",
        "language": "en",
        "chunk_size_ms": 160,
    },
    "audio": {"device": "default", "sample_rate": 16000},
    "overlay": {
        "host": "127.0.0.1",
        "port": 8765,
        "window_size": 5,
        "font_family": "Inter, sans-serif",
        "font_size_px": 42,
        "color": "#ffffff",
        "highlight_color": "#ffd93d",
        "dim_step": 0.25,
        "hide_after_seconds": 2,
        "show_keyword_triggers": True,
    },
    "keywords": {
        "cooldown_seconds": 3,
        "triggers": [
            {"trigger": "change scene", "action": "obs.change_scene", "args": {"scene": "Just Chatting"}},
            {"trigger": "clip", "action": "obs.record_clip"},
            {"trigger": "toggle webcam", "action": "obs.toggle_source", "args": {"source": "Webcam"}},
        ],
    },
    "plugins": {"obs": {"enabled": True, "host": "127.0.0.1", "port": 4455, "password": ""}},
}


def yaml_dump(d):
    import yaml

    return yaml.safe_dump(d, sort_keys=False)


def make_config_case(name, mutator, workdir):
    """Apply mutator to a copy of VALID_BASE, run the original, record.

    The original resolves model_path against the CWD, so chdir into the
    workdir (which holds models/fake.gguf) while loading.
    """
    cfg = json.loads(json.dumps(VALID_BASE))
    error = None
    ok = None
    path = Path(workdir) / "config.yaml"
    prev_cwd = os.getcwd()
    try:
        mutator(cfg)
        path.write_text(yaml_dump(cfg))
        os.chdir(workdir)
        result = load_config(path)
        ok = result
    except ConfigError as e:
        error = str(e)
    except Exception as e:  # TypeError & friends: the original crashes
        error = f"CRASH {type(e).__name__}: {e}"
    finally:
        os.chdir(prev_cwd)
    return {"case": name, "yaml": yaml_dump(cfg), "expected": {"ok": ok, "error": error}}


def config_cases():
    cases = []
    workdir = tempfile.mkdtemp(prefix="logos-cfg-")
    (Path(workdir) / "models").mkdir()
    (Path(workdir) / "models" / "fake.gguf").write_bytes(b"fake")

    def base():
        return json.loads(json.dumps(VALID_BASE))

    # valid full config
    cases.append(make_config_case("valid_full", lambda c: None, workdir))

    # valid minimal (no plugins section)
    def minimal(c):
        del c["plugins"]

    cases.append(make_config_case("valid_minimal", minimal, workdir))

    # valid with float hide_after
    def hide_float(c):
        c["overlay"]["hide_after_seconds"] = 2.5

    cases.append(make_config_case("valid_hide_float", hide_float, workdir))

    # valid it language + other chunk sizes
    for lang in ("it",):
        def lang_m(c, l=lang):
            c["asr"]["language"] = l

        cases.append(make_config_case(f"valid_lang_{lang}", lang_m, workdir))
    for chunk in (80, 320, 560, 1120):
        def chunk_m(c, ch=chunk):
            c["asr"]["chunk_size_ms"] = ch

        cases.append(make_config_case(f"valid_chunk_{chunk}", chunk_m, workdir))

    # invalid: model path missing
    def model_missing(c):
        c["asr"]["model_path"] = "models/missing.gguf"

    cases.append(make_config_case("model_not_found", model_missing, workdir))

    # invalid: language
    def lang_fr(c):
        c["asr"]["language"] = "fr"

    cases.append(make_config_case("lang_invalid", lang_fr, workdir))

    def lang_num(c):
        c["asr"]["language"] = 5

    cases.append(make_config_case("lang_number", lang_num, workdir))

    # invalid: chunk size
    def chunk_bad(c):
        c["asr"]["chunk_size_ms"] = 999

    cases.append(make_config_case("chunk_invalid", chunk_bad, workdir))

    def chunk_str(c):
        c["asr"]["chunk_size_ms"] = "160"

    cases.append(make_config_case("chunk_string", chunk_str, workdir))

    # invalid: sample rate
    def rate_bad(c):
        c["audio"]["sample_rate"] = 44100

    cases.append(make_config_case("rate_invalid", rate_bad, workdir))

    def rate_str(c):
        c["audio"]["sample_rate"] = "16000"

    cases.append(make_config_case("rate_string", rate_str, workdir))

    # invalid: port
    def port_zero(c):
        c["overlay"]["port"] = 0

    cases.append(make_config_case("port_zero", port_zero, workdir))

    def port_big(c):
        c["overlay"]["port"] = 65536

    cases.append(make_config_case("port_too_big", port_big, workdir))

    def port_str(c):
        c["overlay"]["port"] = "8765"

    cases.append(make_config_case("port_string", port_str, workdir))

    # invalid: window_size
    def win_zero(c):
        c["overlay"]["window_size"] = 0

    cases.append(make_config_case("window_zero", win_zero, workdir))

    def win_str(c):
        c["overlay"]["window_size"] = "5"

    cases.append(make_config_case("window_string", win_str, workdir))

    # invalid: dim_step
    def dim_big(c):
        c["overlay"]["dim_step"] = 2

    cases.append(make_config_case("dim_step_too_big", dim_big, workdir))

    def dim_str(c):
        c["overlay"]["dim_step"] = "abc"  # TypeError in the original

    cases.append(make_config_case("dim_step_string", dim_str, workdir))

    # invalid: hide_after_seconds
    def hide_neg(c):
        c["overlay"]["hide_after_seconds"] = -1

    cases.append(make_config_case("hide_negative", hide_neg, workdir))

    def hide_str(c):
        c["overlay"]["hide_after_seconds"] = "x"

    cases.append(make_config_case("hide_string", hide_str, workdir))

    # invalid: cooldown
    def cool_neg(c):
        c["keywords"]["cooldown_seconds"] = -3

    cases.append(make_config_case("cooldown_negative", cool_neg, workdir))

    # invalid: triggers
    def trig_not_list(c):
        c["keywords"]["triggers"] = "clip"

    cases.append(make_config_case("triggers_not_list", trig_not_list, workdir))

    def trig_not_mapping(c):
        c["keywords"]["triggers"] = [123]

    cases.append(make_config_case("trigger_not_mapping", trig_not_mapping, workdir))

    def trig_missing_name(c):
        c["keywords"]["triggers"] = [{"action": "obs.x"}]

    cases.append(make_config_case("trigger_missing_name", trig_missing_name, workdir))

    def trig_name_number(c):
        c["keywords"]["triggers"] = [{"trigger": 123, "action": "obs.x"}]

    cases.append(make_config_case("trigger_name_number", trig_name_number, workdir))

    def trig_name_empty(c):
        c["keywords"]["triggers"] = [{"trigger": "", "action": "obs.x"}]

    cases.append(make_config_case("trigger_name_empty", trig_name_empty, workdir))

    def action_no_dot(c):
        c["keywords"]["triggers"] = [{"trigger": "a", "action": "obsx"}]

    cases.append(make_config_case("action_no_dot", action_no_dot, workdir))

    def action_number(c):
        c["keywords"]["triggers"] = [{"trigger": "a", "action": 5}]  # TypeError in the original

    cases.append(make_config_case("action_number", action_number, workdir))

    def action_missing(c):
        c["keywords"]["triggers"] = [{"trigger": "a"}]

    cases.append(make_config_case("action_missing", action_missing, workdir))

    # invalid: plugins
    def plugins_not_mapping(c):
        c["plugins"] = [1]

    cases.append(make_config_case("plugins_not_mapping", plugins_not_mapping, workdir))

    def plugin_not_mapping(c):
        c["plugins"] = {"obs": 1}

    cases.append(make_config_case("plugin_not_mapping", plugin_not_mapping, workdir))

    def plugin_enabled_str(c):
        c["plugins"]["obs"]["enabled"] = "yes"

    cases.append(make_config_case("plugin_enabled_string", plugin_enabled_str, workdir))

    # missing sections (missing-key errors)
    for section in ("asr", "audio", "overlay", "keywords"):
        def drop_section(c, s=section):
            del c[s]

        cases.append(make_config_case(f"missing_section_{section}", drop_section, workdir))

    # missing file + non-mapping top level. The recorded messages embed
    # the harness's tempdir; mask it as @TMP@ so the Rust test can
    # substitute its own tempdir before comparing.
    missing_file = {
        "case": "missing_file",
        "yaml": None,
        "expected": {"ok": None, "error": None},
    }
    try:
        load_config(Path(workdir) / "nope.yaml")
    except ConfigError as e:
        missing_file["expected"]["error"] = str(e).replace(workdir, "@TMP@")
    cases.append(missing_file)

    non_mapping = {
        "case": "top_level_list",
        "yaml": "- a\n- b\n",
        "file": "list.yaml",
        "expected": {"ok": None, "error": None},
    }
    p = Path(workdir) / "list.yaml"
    p.write_text("- a\n- b\n")
    try:
        load_config(p)
    except ConfigError as e:
        non_mapping["expected"]["error"] = str(e).replace(workdir, "@TMP@")
    cases.append(non_mapping)

    empty_file = {
        "case": "empty_file",
        "yaml": "",
        "file": "empty.yaml",
        "expected": {"ok": None, "error": None},
    }
    p = Path(workdir) / "empty.yaml"
    p.write_text("")
    try:
        load_config(p)
    except ConfigError as e:
        empty_file["expected"]["error"] = str(e).replace(workdir, "@TMP@")
    cases.append(empty_file)

    shutil.rmtree(workdir)
    return cases


# ---------------------------------------------------------------------------
# wordstream cases
# ---------------------------------------------------------------------------


def run_wordstream_case(window_size, history_size, ops):
    emitted = []

    def on_word(event):
        emitted.append([event.text, event.index, event.is_final])

    ws = WordStream(window_size=window_size, on_word=on_word, history_size=history_size)
    snapshots = []
    for op in ops:
        if op[0] == "add_word":
            ws.add_word(op[1], is_final=op[2] if len(op) > 2 else False)
        elif op[0] == "mark_final":
            ws.mark_final(op[1])
        snapshots.append(
            {
                "window": [[e.text, e.index, e.is_final] for e in ws.window],
                "window_text": ws.window_text,
                "finalized_window_text": ws.finalized_window_text,
                "total_words": ws.total_words,
                "emitted": [list(e) for e in emitted],
            }
        )
    return snapshots


def wordstream_cases():
    cases = []

    def add_case(name, window_size, history_size, ops):
        cases.append(
            {
                "case": name,
                "window_size": window_size,
                "history_size": history_size,
                "ops": ops,
                "expected": run_wordstream_case(window_size, history_size, ops),
            }
        )

    add_case("basic_sliding", 3, 64, [
        ["add_word", "Hello"],
        ["add_word", "world"],
        ["add_word", "this"],
        ["add_word", "is"],
        ["add_word", "a"],
        ["add_word", "test"],
    ])
    add_case("finalization", 5, 64, [
        ["add_word", "one"],
        ["add_word", "two"],
        ["add_word", "three"],
        ["mark_final", 0],
        ["mark_final", 1],
        ["add_word", "four"],
        ["mark_final", 2],
        ["mark_final", 3],
    ])
    add_case("mark_final_twice", 5, 64, [
        ["add_word", "a"],
        ["add_word", "b"],
        ["mark_final", 0],
        ["mark_final", 0],
    ])
    add_case("mark_final_out_of_history", 1, 3, [
        ["add_word", "w0"],
        ["add_word", "w1"],
        ["add_word", "w2"],
        ["add_word", "w3"],
        ["mark_final", 0],
        ["add_word", "w4"],
    ])
    add_case("empty_word", 5, 64, [
        ["add_word", ""],
        ["add_word", "x"],
    ])
    add_case("unicode_words", 5, 64, [
        ["add_word", "càffè"],
        ["add_word", "İstanbul"],
        ["add_word", "🚀"],
        ["add_word", "naïve"],
        ["mark_final", 0],
        ["mark_final", 1],
        ["mark_final", 2],
        ["mark_final", 3],
    ])
    add_case("punct_only_words", 5, 64, [
        ["add_word", "."],
        ["add_word", "Ask"],
        ["mark_final", 0],
        ["mark_final", 1],
    ])
    add_case("single_word_window", 1, 64, [
        ["add_word", "first"],
        ["add_word", "second"],
        ["add_word", "third"],
    ])
    return cases


# ---------------------------------------------------------------------------
# keywords cases
# ---------------------------------------------------------------------------


def normalize_cases():
    texts = [
        "  Hello   WORLD  ",
        "",
        "   ",
        "tab\there\nand\nnewline",
        "càffè",
        "İstanbul",
        "KELVIN K",
        "STRASSE",
        "a\u00a0b\u00a0\u00a0c",  # non-breaking spaces
        "zero\u200bwidth",  # zero-width space
        "digits ١٢٣",  # Arabic-Indic digits
        "emoji 🚀 here",
        "MIXED Case and UPPER",
        "\u00df ß lower stays",
        "a\rb\tc",
    ]
    return [{"case": f"normalize_{i}", "text": t, "expected": _normalize(t)} for i, t in enumerate(texts)]


def matching_cases():
    """Fire behavior of KeywordEngine._check with a controllable clock.

    Runs inside an event loop because _check spawns dispatch tasks.
    """
    cases = []

    def make_engine(triggers, cooldown):
        config = {
            "keywords": {"cooldown_seconds": cooldown, "triggers": triggers},
            "overlay": {"show_keyword_triggers": True},
        }
        dispatched = []
        broadcasted = []

        async def fake_dispatch(plugin, action, args):
            dispatched.append([plugin, action, args])

        engine = KeywordEngine(config, None, dispatch=fake_dispatch, broadcast=broadcasted.append)
        return engine, dispatched, broadcasted

    async def run():
        import core.keywords as kw

        real_monotonic = time.monotonic
        t = [100.0]
        kw.time.monotonic = lambda: t[0]

        # Case 1: basic fire + cooldown with injected time.
        engine, dispatched, broadcasted = make_engine(
            [{"trigger": "Clip", "action": "obs.record_clip"}], 3
        )
        engine._check("save the clip")
        await asyncio.sleep(0)
        fired1 = list(dispatched)
        t[0] = 101.0
        engine._check("save the clip again")
        await asyncio.sleep(0)
        fired2 = list(dispatched)
        t[0] = 103.5
        engine._check("save the clip again")
        await asyncio.sleep(0)
        fired3 = list(dispatched)
        cases.append(
            {
                "case": "cooldown_sequence",
                "triggers": [{"trigger": "Clip", "action": "obs.record_clip"}],
                "cooldown": 3,
                "steps": [
                    {"text": "save the clip", "now": 100.0, "dispatched": fired1},
                    {"text": "save the clip again", "now": 101.0, "dispatched": fired2},
                    {"text": "save the clip again", "now": 103.5, "dispatched": fired3},
                ],
            }
        )

        # Case 2: multiple triggers, one text, zero cooldown.
        engine, dispatched, broadcasted = make_engine(
            [
                {"trigger": "change scene", "action": "obs.change_scene", "args": {"scene": "X"}},
                {"trigger": "clip", "action": "obs.record_clip"},
            ],
            0,
        )
        engine._check("please change scene and clip it")
        await asyncio.sleep(0)
        cases.append(
            {
                "case": "multi_trigger",
                "triggers": [
                    {"trigger": "change scene", "action": "obs.change_scene", "args": {"scene": "X"}},
                    {"trigger": "clip", "action": "obs.record_clip"},
                ],
                "cooldown": 0,
                "text": "please change scene and clip it",
                "dispatched": [list(d) for d in dispatched],
                "broadcasted": [dict(b) for b in broadcasted],
            }
        )

        # Case 3: case-insensitive + whitespace normalization in window text.
        engine, dispatched, broadcasted = make_engine(
            [{"trigger": "Toggle Webcam", "action": "obs.toggle_source", "args": {"source": "W"}}], 0
        )
        engine._check("TOGGLE    webcam now")
        await asyncio.sleep(0)
        cases.append(
            {
                "case": "case_insensitive",
                "triggers": [{"trigger": "Toggle Webcam", "action": "obs.toggle_source", "args": {"source": "W"}}],
                "cooldown": 0,
                "text": "TOGGLE    webcam now",
                "dispatched": [list(d) for d in dispatched],
            }
        )

        # Case 4: substring semantics — "clip" matches inside "clipping".
        engine, dispatched, broadcasted = make_engine([{"trigger": "clip", "action": "obs.record_clip"}], 0)
        engine._check("clipping the footage")
        await asyncio.sleep(0)
        cases.append(
            {
                "case": "substring_match",
                "triggers": [{"trigger": "clip", "action": "obs.record_clip"}],
                "cooldown": 0,
                "text": "clipping the footage",
                "dispatched": [list(d) for d in dispatched],
            }
        )

        # Case 5: trigger with punctuation.
        engine, dispatched, broadcasted = make_engine([{"trigger": "stop.", "action": "obs.record_clip"}], 0)
        engine._check("and stop. right there")
        await asyncio.sleep(0)
        cases.append(
            {
                "case": "punct_trigger",
                "triggers": [{"trigger": "stop.", "action": "obs.record_clip"}],
                "cooldown": 0,
                "text": "and stop. right there",
                "dispatched": [list(d) for d in dispatched],
            }
        )

        # Case 6: unicode trigger (Turkish İ).
        engine, dispatched, broadcasted = make_engine([{"trigger": "İstanbul", "action": "obs.record_clip"}], 0)
        engine._check("going to ISTANBUL soon")
        await asyncio.sleep(0)
        cases.append(
            {
                "case": "unicode_trigger",
                "triggers": [{"trigger": "İstanbul", "action": "obs.record_clip"}],
                "cooldown": 0,
                "text": "going to ISTANBUL soon",
                "dispatched": [list(d) for d in dispatched],
            }
        )

        kw.time.monotonic = real_monotonic

    asyncio.run(run())
    return cases


# ---------------------------------------------------------------------------


def main():
    config = config_cases()
    with open(OUT_DIR / "cases_config.jsonl", "w", encoding="utf-8") as f:
        for c in config:
            f.write(json.dumps(c, ensure_ascii=False) + "\n")

    wordstream = wordstream_cases()
    with open(OUT_DIR / "cases_wordstream.jsonl", "w", encoding="utf-8") as f:
        for c in wordstream:
            f.write(json.dumps(c, ensure_ascii=False) + "\n")

    norm = normalize_cases()
    with open(OUT_DIR / "cases_keywords_normalize.jsonl", "w", encoding="utf-8") as f:
        for c in norm:
            f.write(json.dumps(c, ensure_ascii=False) + "\n")

    matching = matching_cases()
    with open(OUT_DIR / "cases_keywords_match.jsonl", "w", encoding="utf-8") as f:
        for c in matching:
            f.write(json.dumps(c, ensure_ascii=False) + "\n")

    print(f"recorded: {len(config)} config, {len(wordstream)} wordstream, "
          f"{len(norm)} normalize, {len(matching)} matching cases -> {OUT_DIR}")


if __name__ == "__main__":
    main()