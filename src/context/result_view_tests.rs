//! Regression tests for `result_view::worker_result` (stage-1 result-view
//! slimming): containment dedup that keeps the final text inline and folds
//! the streamed delivery, and the summary+pointer folding of large metadata
//! fields. Fixtures are pure in-memory JSON: no processes, no waiting.

use super::result_view::worker_result;
use serde_json::{Value, json};

fn received(final_message: Option<&str>, delivery: &str) -> Value {
    json!({
        "final_message": final_message,
        "delivery": delivery,
        "observations": [],
        "events": []
    })
}

fn claude_output(summary: &str, final_message: Option<&str>, delivery: &str) -> Value {
    json!({
        "worker": {"task_id": "t1", "status": "completed", "summary": summary},
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": null,
        "claude": {"outcome": {"final_message": final_message, "delivery": delivery}},
        "codex": null,
        "antigravity": null,
        "grok": null
    })
}

fn pi_output(summary: &str, final_message: Option<&str>, delivery: &str) -> Value {
    json!({
        "worker": {"task_id": "t1", "status": "completed", "summary": summary},
        "candidate": {"state": "not_applicable"},
        "native": {"outcome": {"final_message": final_message, "delivery": delivery}},
        "generic": null,
        "claude": null,
        "codex": null,
        "antigravity": null,
        "grok": null
    })
}

/// An exact copy collapses into the first inline text: the final report
/// appears once, the delivery becomes a `same_content_as` reference.
#[test]
fn exact_copy_summary_and_delivery_collapse_to_one_inline() {
    let text = "final report body".repeat(100);
    let output = worker_result(
        "t1",
        claude_output(&text, Some(&text), &text),
        &received(Some(&text), &text),
        None,
    )
    .expect("view");
    assert_eq!(output["worker"]["summary"], json!(text));
    let delivery = &output["claude"]["outcome"]["delivery"];
    assert_eq!(delivery["same_content_as"], json!("/worker/summary"));
    assert_eq!(delivery["pointer"], json!("/received/delivery"));
    assert_eq!(delivery["total_bytes"], json!(text.len()));
    let final_message = &output["claude"]["outcome"]["final_message"];
    assert_eq!(final_message["same_content_as"], json!("/worker/summary"));
    assert_eq!(
        final_message["pointer"],
        json!("/received/delivery"),
        "the text equals the received delivery, which is checked first"
    );
    assert!(
        output.as_object().unwrap().get("end_facts").is_none(),
        "a completed task with fully visible texts carries no end_facts"
    );
}

/// The streamed shape: delivery = progress + final report. The summary
/// stays an inline string, final_message is an exact copy, delivery folds
/// with `ends_with` and the progress byte count.
#[test]
fn streamed_delivery_folds_into_summary_with_extra_bytes() {
    let final_text = "终稿报告：改动完成，测试通过。";
    let progress = "中间进度：先改了一个文件\n再跑了测试\n";
    let delivery = format!("{progress}{final_text}");
    let output = worker_result(
        "t1",
        claude_output(final_text, Some(final_text), &delivery),
        &received(Some(final_text), &delivery),
        None,
    )
    .expect("view");
    assert_eq!(
        output["worker"]["summary"],
        json!(final_text),
        "the summary stays an inline string"
    );
    let folded = &output["claude"]["outcome"]["delivery"];
    assert_eq!(folded["ends_with"], json!("/worker/summary"));
    assert_eq!(folded["extra_bytes"], json!(progress.len()));
    assert_eq!(folded["total_bytes"], json!(delivery.len()));
    let serialized = serde_json::to_string(&output).expect("encode");
    assert_eq!(
        serialized.matches(final_text).count(),
        1,
        "the final report bytes appear exactly once in the view"
    );
    assert!(
        !serialized.contains(progress.trim()),
        "the streamed progress is not inlined"
    );
    assert!(
        output.as_object().unwrap().get("end_facts").is_none(),
        "a small streamed progress below the kilobyte threshold stays silent"
    );
}

/// When the received delivery is longer than the copy kept in the
/// outcome, the received overwrite makes the outcome carry the received
/// text; the fold then points at `/received/delivery`.
#[test]
fn fold_pointer_prefers_received_delivery_copy() {
    let final_text = "report end";
    let outcome_text = final_text.to_owned();
    let longer = format!("progress\n{outcome_text}");
    // The longer received delivery overwrites the outcome copy inside
    // worker_result itself before dedup runs; the fixture only supplies
    // the real inputs.
    let output_json = pi_output(final_text, Some(final_text), &outcome_text);
    let output = worker_result(
        "t1",
        output_json,
        &received(Some(final_text), &longer),
        None,
    )
    .expect("view");
    let folded = &output["native"]["outcome"]["delivery"];
    assert_eq!(folded["ends_with"], json!("/worker/summary"));
    assert_eq!(
        folded["pointer"],
        json!("/received/delivery"),
        "the pointer names the received copy the text came from"
    );
    assert!(
        output.as_object().unwrap().get("end_facts").is_none(),
        "a completed pi task without abnormality or hidden bulk stays silent"
    );
}

/// A placeholder summary that is not the delivery's tail must not fold the
/// delivery: both stay readable.
#[test]
fn mismatched_summary_never_folds_delivery() {
    let summary = "Claude Code returned no assistant text; inspect the event log";
    let delivery = "some partial streamed text";
    let output = worker_result(
        "t1",
        claude_output(summary, None, delivery),
        &received(None, delivery),
        None,
    )
    .expect("view");
    assert_eq!(output["worker"]["summary"], json!(summary));
    assert_eq!(
        output["claude"]["outcome"]["delivery"],
        json!(delivery),
        "a summary that does not match the delivery tail leaves both inline"
    );
}

/// An over-budget summary becomes an inline:false pointer; the delivery
/// still folds against it and no body text is inlined. The folded copies
/// must not consume the budget: an independent text measured AFTER the
/// folded delivery stays inline only because the fold charged nothing.
#[test]
fn oversized_summary_stays_canonical_and_folded_delivery_costs_nothing() {
    let summary = "x".repeat(200 * 1024);
    // Production shape with no received final_message (the native report
    // was never delivered as one): only the streamed delivery overwrites
    // the outcome delivery copies. The independent text sits in a second
    // backend's final_message, measured AFTER the folded deliveries.
    let streamed_delivery = format!("progress\n{summary}");
    let outcome_delivery = "the shorter outcome copy".to_owned();
    // The independent text is sized to exactly exhaust the budget:
    // serde_json byte length 6144 -> ceil(6144/3) = 2048 estimated tokens
    // against a 2048 limit — it fits exactly. One wrongly charged token
    // anywhere before it (the folded delivery leaking even a single
    // token) overflows the limit and turns it into a pointer — the
    // inline assertion below is an exact budget-leak tripwire.
    let filler = 6144 - 2 - "independent codex text".len();
    let independent = "independent codex text".to_owned() + &"y".repeat(filler);
    assert_eq!(independent.len() + 2, 6144);
    let mut output_json = claude_output(&summary, Some(&summary), &outcome_delivery);
    output_json["codex"] = json!({"outcome": {"final_message": independent, "delivery": ""}});
    // remaining = 4096 - 2048 = 2048 tokens.
    let output = worker_result(
        "t1",
        output_json,
        &received(None, &streamed_delivery),
        Some(4096),
    )
    .expect("view");
    let kept = &output["worker"]["summary"];
    assert_eq!(kept["inline"], json!(false));
    assert_eq!(kept["read_with"], json!("read_delivery"));
    assert_eq!(
        kept["pointer"],
        json!("/last_result/summary"),
        "the summary is not a copy of either received text"
    );
    let folded = &output["claude"]["outcome"]["delivery"];
    assert_eq!(
        folded["ends_with"],
        json!("/worker/summary"),
        "the fold references the view path even when the canonical copy is a pointer"
    );
    assert_eq!(
        folded["pointer"],
        json!("/received/delivery"),
        "the folded text is the received streamed copy"
    );
    assert_eq!(folded["extra_bytes"], json!("progress\n".len()));
    let exact_copy = &output["claude"]["outcome"]["final_message"];
    assert_eq!(
        exact_copy["same_content_as"],
        json!("/worker/summary"),
        "the exact final copy also folds, costing nothing"
    );
    let serialized = serde_json::to_string(&output).expect("encode");
    assert!(
        !serialized.contains(&summary[..1000]),
        "no body text is inlined"
    );
    assert_eq!(
        output["codex"]["outcome"]["final_message"],
        json!(independent),
        "proof the fold cost nothing: a text measured after it still fits the strict budget"
    );
}

/// Antigravity with partial copies in both stores: the longest copy wins,
/// and the (equal) delivery folds into the summary.
#[test]
fn antigravity_incomplete_longest_copy_wins_and_delivery_folds() {
    let summary_text = "the complete surviving outcome text";
    let output_json = json!({
        "worker": {"task_id": "t1", "status": "needs_review", "summary": summary_text},
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": null,
        "claude": null,
        "codex": null,
        "antigravity": {
            "events_truncated": true,
            "session_options": {"models": [1, 2], "modes": []},
            "outcome": {"final_message": null, "delivery": summary_text, "truncated": true}
        },
        "grok": null
    });
    // The received prefix is shorter than the bounded outcome copy.
    let received = json!({
        "final_message": null,
        "delivery": "the complete surv",
        "observations": [],
        "events": []
    });
    let output = worker_result("t1", output_json, &received, None).expect("view");
    assert_eq!(output["worker"]["summary"], json!(summary_text));
    let folded = &output["antigravity"]["outcome"]["delivery"];
    assert_eq!(folded["same_content_as"], json!("/worker/summary"));
    let options = &output["antigravity"]["session_options"];
    assert_eq!(options["original_ref"], json!("tt1/delivery"));
    assert_eq!(options["pointer"], json!("/antigravity/session_options"));
    assert!(
        options.get("summary").is_none(),
        "plain two-piece pointer, no summary: {options}"
    );
    assert!(
        output.as_object().unwrap().get("end_facts").is_none(),
        "a needs_review antigravity record without abnormality evidence stays silent"
    );
}

/// Empty strings are inert: never folded into objects, never matching.
#[test]
fn empty_texts_never_fold() {
    let output =
        worker_result("t1", claude_output("", None, ""), &received(None, ""), None).expect("view");
    assert_eq!(output["worker"]["summary"], json!(""));
    assert_eq!(output["claude"]["outcome"]["delivery"], json!(""));
}

/// The generic agent's native_result stays a plain two-piece pointer; the
/// dead finalText copy inside it plays no role in dedup anymore.
#[test]
fn generic_native_result_stays_two_piece_pointer() {
    let final_text = "the report";
    let output_json = json!({
        "worker": {"task_id": "t1", "status": "needs_review", "summary": final_text},
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": {
            "final_message": final_text,
            "delivery": format!("progress {final_text}"),
            "native_result": {"stopReason": "end_turn", "_meta": {"genericAgent": {"finalText": final_text}}}
        },
        "claude": null,
        "codex": null,
        "antigravity": null,
        "grok": null
    });
    let output = worker_result(
        "t1",
        output_json,
        &received(Some(final_text), &format!("progress {final_text}")),
        None,
    )
    .expect("view");
    let native_result = &output["generic"]["native_result"];
    assert_eq!(native_result["original_ref"], json!("tt1/delivery"));
    assert_eq!(native_result["pointer"], json!("/generic/native_result"));
    assert!(native_result.get("summary").is_none());
    let delivery = &output["generic"]["delivery"];
    assert_eq!(delivery["ends_with"], json!("/worker/summary"));
    assert!(
        output.as_object().unwrap().get("end_facts").is_none(),
        "a generic fixture without termination evidence stays silent"
    );
}

fn command(seq: u64, command: &str, exit_code: Option<i64>, timed_out: bool) -> Value {
    json!({
        "kind": "command",
        "seq": seq,
        "command": command,
        "exit_code": exit_code,
        "timed_out": timed_out,
        "current_dir": "/repo"
    })
}

fn edit(seq: u64, paths: &[&str]) -> Value {
    json!({"kind": "edit", "seq": seq, "paths": paths})
}

fn grok_output(activity: Vec<Value>, dropped: u64, unparsed: u64) -> Value {
    json!({
        "worker": {"task_id": "t1", "status": "completed", "summary": "done"},
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": null,
        "claude": null,
        "codex": null,
        "antigravity": null,
        "grok": {
            "outcome": {"final_message": "done"},
            "activity": activity,
            "activity_dropped": dropped,
            "activity_unparsed": unparsed
        }
    })
}

/// The activity summary keeps the tail from the last edit verbatim,
/// counts a null-exit command as not-ok, and reports drop/unparse counts.
#[test]
fn grok_activity_summary_counts_and_tail() {
    let activity = vec![
        command(1, "cargo build", Some(0), false),
        command(2, "false", None, false),
        command(3, "bad", Some(1), false),
        edit(4, &["src/a.rs"]),
    ];
    let output =
        worker_result("t1", grok_output(activity, 7, 2), &received(None, ""), None).expect("view");
    let folded = &output["grok"]["activity"];
    assert_eq!(folded["original_ref"], json!("tt1/delivery"));
    assert_eq!(folded["pointer"], json!("/grok/activity"));
    let summary = &folded["summary"];
    assert_eq!(summary["entries"], json!(4));
    assert_eq!(summary["commands"], json!(3));
    assert_eq!(summary["edits"], json!(1));
    assert_eq!(summary["last_edit_seq"], json!(4));
    assert_eq!(summary["commands_after_last_edit"], json!(0));
    assert_eq!(summary["not_ok_after_last_edit"], json!(0));
    assert_eq!(
        summary["before_tail_not_ok"],
        json!(2),
        "the null-exit and exit-1 commands before the tail count as not-ok"
    );
    assert_eq!(
        summary["omitted_entries"],
        json!(3),
        "the tail starts at the last edit; the commands before it are omitted"
    );
    assert_eq!(summary["dropped"], json!(7));
    assert_eq!(summary["unparsed"], json!(2));
    let tail = summary["tail_entries"].as_array().expect("tail");
    assert_eq!(tail.len(), 1, "the tail runs from the last edit");
    assert_eq!(tail[0], json!({"kind":"edit","seq":4,"paths":["src/a.rs"]}));
    assert!(folded["total_bytes"].as_u64().unwrap() > 100);
    assert!(
        output.as_object().unwrap().get("end_facts").is_none(),
        "a completed grok task without abnormality evidence stays silent"
    );
}

/// A command longer than 500 characters keeps head-300 and tail-200 so the
/// trailing `|| true` stays visible.
#[test]
fn grok_activity_long_command_keeps_tail_visible() {
    let long = format!("{} || true", "y".repeat(600));
    let activity = vec![edit(1, &["src/a.rs"]), command(2, &long, Some(0), false)];
    let output =
        worker_result("t1", grok_output(activity, 0, 0), &received(None, ""), None).expect("view");
    let tail = &output["grok"]["activity"]["summary"]["tail_entries"][1];
    assert_eq!(tail["command_truncated"], json!(true));
    let text = tail["command"].as_str().expect("command");
    assert!(
        text.ends_with(" || true"),
        "the command tail survives truncation: {text}"
    );
    assert!(text.contains("...[truncated]..."));
    assert!(text.chars().count() < 520);
}

/// Without any edit, or with more than 20 entries after the last edit, the
/// tail is the last 20 entries and the omission is counted.
#[test]
fn grok_activity_tail_cap_and_no_edit_fallback() {
    let mut activity = vec![edit(1, &["src/a.rs"])];
    for seq in 2..=26 {
        activity.push(command(seq, "false", Some(1), false));
    }
    let output =
        worker_result("t1", grok_output(activity, 0, 0), &received(None, ""), None).expect("view");
    let summary = &output["grok"]["activity"]["summary"];
    assert_eq!(summary["entries"], json!(26));
    assert_eq!(summary["commands_after_last_edit"], json!(25));
    assert_eq!(summary["not_ok_after_last_edit"], json!(25));
    assert_eq!(summary["omitted_entries"], json!(6));
    assert_eq!(summary["before_tail_not_ok"], json!(5));
    // The five not-ok commands before the tail plus the twenty in it
    // account for every not-ok command after the last edit.
    let tail = summary["tail_entries"].as_array().expect("tail");
    assert_eq!(tail.len(), 20);
    assert_eq!(tail[0]["seq"], json!(7));
    assert_eq!(tail[19]["seq"], json!(26));

    let commands_only: Vec<Value> = (1..=25u64)
        .map(|seq| command(seq, "true", Some(0), false))
        .collect();
    let output = worker_result(
        "t1",
        grok_output(commands_only, 0, 0),
        &received(None, ""),
        None,
    )
    .expect("view");
    let summary = &output["grok"]["activity"]["summary"];
    assert_eq!(summary["last_edit_seq"], Value::Null);
    assert_eq!(summary["commands_after_last_edit"], json!(25));
    assert_eq!(summary["omitted_entries"], json!(5));
    assert_eq!(summary["tail_entries"].as_array().unwrap().len(), 20);
}

fn observation(head: &str, status: &str, diff_stat: &str, truncated: bool) -> Value {
    json!({
        "head": {"text": head, "truncated": false, "error": null},
        "status": {"text": status, "truncated": false, "error": null},
        "diff_stat": {"text": diff_stat, "truncated": truncated, "error": null},
        "attribution": "observed"
    })
}

fn output_with_observations(before: Value, after: Value) -> Value {
    let mut output = pi_output("done", Some("done"), "done");
    output["native"]["before"] = before;
    output["native"]["after"] = after;
    output
}

/// Git observations fold into count summaries; a truncated diff stat must
/// not pass a partial line off as the totals line.
#[test]
fn git_observation_summary_and_truncated_diff_stat() {
    let before = observation(
        "abc123def456\n",
        "M src/a.rs\n?? new-file.txt\n",
        " src/a.rs | 2 ++\n 1 file changed, 2 insertions(+)\n",
        false,
    );
    let mut truncated_obs = observation("abc123\n", "", " src/a.rs | 2 ", true);
    truncated_obs["status"]["error"] =
        json!("git status: fatal: not a git repository\nsecond line detail");
    let output = worker_result(
        "t1",
        output_with_observations(before, truncated_obs),
        &received(None, ""),
        None,
    )
    .expect("view");
    let before_summary = &output["native"]["before"]["summary"];
    assert_eq!(before_summary["head"], json!("abc123def456"));
    assert_eq!(before_summary["status_lines"], json!(2));
    assert_eq!(before_summary["untracked"], json!(1));
    assert_eq!(
        before_summary["diff_stat_tail"],
        json!("1 file changed, 2 insertions(+)")
    );
    assert_eq!(before_summary["truncated"], json!(false));
    assert_eq!(before_summary["errors"], json!([]));
    assert_eq!(output["native"]["before"]["pointer"], json!("/pi/before"));
    let after_summary = &output["native"]["after"]["summary"];
    assert_eq!(
        after_summary["diff_stat_tail"],
        Value::Null,
        "a truncated diff stat has no reliable totals line"
    );
    assert_eq!(after_summary["truncated"], json!(true));
    assert_eq!(
        after_summary["errors"],
        json!(["git status: fatal: not a git repository"]),
        "errors keep their first line only"
    );
}

fn receipt(processes: Vec<Value>, diagnostic: Option<String>) -> Value {
    json!({
        "version": 1,
        "token": "tok",
        "adapterPid": 4242,
        "phase": "closed",
        "processes": processes,
        "diagnostic": diagnostic
    })
}

fn owned(pid: u32, exited: bool) -> Value {
    json!({"pid": pid, "group": false, "kind": "pi", "exited": exited, "start_token": "tok"})
}

fn output_with_receipt(receipt: Value) -> Value {
    let mut output = pi_output("done", Some("done"), "done");
    output["native"]["ownership_receipt"] = receipt;
    output
}

/// The receipt summary reports counts; a process that never exited is
/// preserved whole inside `not_exited` — never hidden.
#[test]
fn ownership_receipt_keeps_unexited_processes_whole() {
    let receipt = receipt(
        vec![owned(100, true), owned(101, true), owned(102, false)],
        None,
    );
    let output = worker_result(
        "t1",
        output_with_receipt(receipt),
        &received(None, ""),
        None,
    )
    .expect("view");
    let folded = &output["native"]["ownership_receipt"];
    assert_eq!(folded["pointer"], json!("/pi/ownership_receipt"));
    let summary = &folded["summary"];
    assert_eq!(summary["adapter_pid"], json!(4242));
    assert_eq!(summary["phase"], json!("closed"));
    assert_eq!(summary["processes"], json!(3));
    assert_eq!(summary["exited"], json!(2));
    let not_exited = summary["not_exited"].as_array().expect("not_exited");
    assert_eq!(not_exited.len(), 1);
    assert_eq!(not_exited[0]["pid"], json!(102));
    assert_eq!(not_exited[0]["exited"], json!(false));
    assert_eq!(
        not_exited[0]["start_token"],
        json!("tok"),
        "the process record survives whole"
    );
    assert_eq!(summary["diagnostic"], Value::Null);
}

/// When every process exited, `not_exited` is omitted entirely.
#[test]
fn ownership_receipt_all_exited_omits_not_exited() {
    let receipt = receipt(vec![owned(100, true)], Some("d".repeat(400)));
    let output = worker_result(
        "t1",
        output_with_receipt(receipt),
        &received(None, ""),
        None,
    )
    .expect("view");
    let summary = &output["native"]["ownership_receipt"]["summary"];
    assert!(
        summary.get("not_exited").is_none(),
        "no hanging processes, no not_exited key"
    );
    assert_eq!(summary["diagnostic_truncated"], json!(true));
    assert_eq!(summary["diagnostic"].as_str().unwrap().chars().count(), 300);
}

/// `generic.owned_processes` folds the same way.
#[test]
fn generic_owned_processes_summary() {
    let output_json = json!({
        "worker": {"task_id": "t1", "status": "completed", "summary": "done"},
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": {
            "final_message": "done",
            "delivery": "done",
            "owned_processes": [owned(200, true), owned(201, false)]
        },
        "claude": null,
        "codex": null,
        "antigravity": null,
        "grok": null
    });
    let output = worker_result("t1", output_json, &received(None, ""), None).expect("view");
    let summary = &output["generic"]["owned_processes"]["summary"];
    assert_eq!(summary["processes"], json!(2));
    assert_eq!(summary["exited"], json!(1));
    assert_eq!(summary["not_exited"][0]["pid"], json!(201));
    assert_eq!(
        output["generic"]["owned_processes"]["pointer"],
        json!("/generic/owned_processes")
    );
}

/// Corrupt metadata must fail loudly: a receipt or activity that does not
/// match its recorded structure is an error, never a silently dropped
/// summary.
#[test]
fn corrupt_metadata_is_an_error_not_a_silent_drop() {
    let mut output = pi_output("done", Some("done"), "done");
    output["native"]["ownership_receipt"] = json!({"version": "wrong-type"});
    let error =
        worker_result("t1", output, &received(None, ""), None).expect_err("corrupt receipt errors");
    assert!(error.contains("ownership_receipt"), "{error}");

    let mut output = grok_output(vec![json!({"kind": "unknown-shape"})], 0, 0);
    output["grok"]["activity"] = json!({"not": "an array"});
    let error = worker_result("t1", output, &received(None, ""), None)
        .expect_err("corrupt activity errors");
    assert!(error.contains("activity"), "{error}");
}

// REMOVED: superseded by persisted_pointer_roundtrip_reads_back_exact_originals

/// A realistic large result slims to about the final report plus a small
/// constant; the final bytes appear exactly once.
#[test]
fn large_streamed_result_slims_to_final_report_once() {
    let final_text = "终稿".to_owned() + &"报告内容。".repeat(5000);
    let progress = "进度行\n".repeat(20000);
    let delivery = format!("{progress}{final_text}");
    let activity: Vec<Value> = (1..=100u64)
        .map(|seq| command(seq, &format!("echo {}", "z".repeat(200)), Some(0), false))
        .collect();
    let mut output_json = grok_output(activity, 50, 4);
    output_json["worker"]["summary"] = json!(final_text);
    output_json["grok"]["outcome"]["final_message"] = json!(final_text);
    output_json["native"] = json!({
        "outcome": {"final_message": final_text, "delivery": delivery},
        "before": observation("abc\n", &"M f\n".repeat(3000), " x | 1 +\n 1 file changed\n", false),
        "ownership_receipt": receipt((0..60).map(|p| owned(1000 + p as u32, true)).collect(), None)
    });
    let output = worker_result(
        "t1",
        output_json,
        &received(Some(&final_text), &delivery),
        None,
    )
    .expect("view");
    let serialized = serde_json::to_string(&output).expect("encode");
    assert_eq!(
        serialized.matches(&final_text).count(),
        1,
        "the final report bytes appear exactly once"
    );
    assert!(
        !serialized.contains("进度行"),
        "the 100 KB of streamed progress is not inlined"
    );
    let budget = final_text.len() + 32 * 1024;
    assert!(
        serialized.len() < budget,
        "the view is the final report plus a bounded constant: {} < {budget}",
        serialized.len()
    );
}

/// The codex backend takes the same path: delivery folds, no inline copy.
#[test]
fn codex_streamed_delivery_folds_the_same_way() {
    let final_text = "codex final";
    let delivery = format!("thinking\n{final_text}");
    let output_json = json!({
        "worker": {"task_id": "t1", "status": "completed", "summary": final_text},
        "candidate": {"state": "not_applicable"},
        "native": null, "generic": null, "claude": null,
        "codex": {"outcome": {"final_message": final_text, "delivery": delivery}},
        "antigravity": null, "grok": null
    });
    let output = worker_result(
        "t1",
        output_json,
        &received(Some(final_text), &delivery),
        None,
    )
    .expect("view");
    assert_eq!(output["worker"]["summary"], json!(final_text));
    assert_eq!(
        output["codex"]["outcome"]["final_message"]["same_content_as"],
        json!("/worker/summary")
    );
    assert_eq!(
        output["codex"]["outcome"]["delivery"]["ends_with"],
        json!("/worker/summary")
    );
    assert!(
        output.as_object().unwrap().get("end_facts").is_none(),
        "a completed codex task with a small progress delta stays silent"
    );
}

/// When several kept copies are suffixes of the delivery, the fold picks
/// the LONGEST one — the tightest container — not whichever came last.
#[test]
fn multiple_suffixes_fold_into_the_longest_match() {
    let summary = "报告终稿";
    let final_message = "终稿";
    let delivery = format!("进度{summary}");
    let output = worker_result(
        "t1",
        claude_output(summary, Some(final_message), &delivery),
        &received(Some(final_message), &delivery),
        None,
    )
    .expect("view");
    let folded = &output["claude"]["outcome"]["delivery"];
    assert_eq!(
        folded["ends_with"],
        json!("/worker/summary"),
        "the longest matching suffix wins over the shorter final_message"
    );
    assert_eq!(folded["extra_bytes"], json!("进度".len()));
}

/// `activity_dropped`/`activity_unparsed` are part of the recorded audit
/// counts: a missing or wrongly typed value is an error, never a silent 0.
#[test]
fn grok_activity_counters_must_be_real_numbers() {
    let mut output_json = grok_output(vec![command(1, "true", Some(0), false)], 0, 0);
    output_json["grok"]["activity_dropped"] = json!("8");
    let error = worker_result("t1", output_json, &received(None, ""), None)
        .expect_err("a string counter is an error");
    assert!(error.contains("activity_dropped"), "{error}");

    let mut output_json = grok_output(vec![command(1, "true", Some(0), false)], 0, 0);
    output_json["grok"]
        .as_object_mut()
        .unwrap()
        .remove("activity_unparsed");
    let error = worker_result("t1", output_json, &received(None, ""), None)
        .expect_err("a missing counter is an error");
    assert!(error.contains("activity_unparsed"), "{error}");

    let output_json = grok_output(vec![command(1, "true", Some(0), false)], 0, 0);
    worker_result("t1", output_json, &received(None, ""), None).expect("real zero counters pass");
}

/// Entries after the last edit keep their exact shape: a command whose
/// exit code is null stays explicitly null in the tail.
#[test]
fn grok_tail_after_edit_preserves_null_exit_code() {
    let activity = vec![
        edit(1, &["src/a.rs"]),
        command(2, "cargo test", None, false),
        command(3, "cargo build", Some(0), false),
    ];
    let output =
        worker_result("t1", grok_output(activity, 0, 0), &received(None, ""), None).expect("view");
    let tail = &output["grok"]["activity"]["summary"]["tail_entries"];
    assert_eq!(tail.as_array().unwrap().len(), 3);
    assert_eq!(tail[1]["exit_code"], Value::Null);
    assert!(
        tail[1].as_object().unwrap().contains_key("exit_code"),
        "the null is explicit, not a missing key"
    );
    assert_eq!(
        output["grok"]["activity"]["summary"]["not_ok_after_last_edit"],
        json!(1),
        "a null exit code counts as not-ok"
    );
}

/// A multi-byte command truncates at exact character boundaries: head is
/// the first 300 characters, tail the last 200.
#[test]
fn grok_long_multibyte_command_truncates_at_char_boundaries() {
    let head_char = "汉";
    let tail_char = "é";
    let command_text = format!(
        "{}{}{}",
        head_char.repeat(300),
        " middle ".repeat(100),
        tail_char.repeat(200)
    );
    let activity = vec![edit(1, &["a"]), command(2, &command_text, Some(0), false)];
    let output =
        worker_result("t1", grok_output(activity, 0, 0), &received(None, ""), None).expect("view");
    let text = output["grok"]["activity"]["summary"]["tail_entries"][1]["command"]
        .as_str()
        .expect("command");
    let expected = format!(
        "{}\n...[truncated]...\n{}",
        head_char.repeat(300),
        tail_char.repeat(200)
    );
    assert_eq!(text, expected, "exact head-300 plus tail-200 characters");
}

/// An edit with more than 20 paths keeps the first 20 and counts the rest.
#[test]
fn grok_edit_paths_cap_counts_omissions() {
    let paths: Vec<String> = (0..21).map(|n| format!("src/file{n}.rs")).collect();
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    let activity = vec![
        edit(1, &path_refs),
        command(2, "cargo test", Some(0), false),
    ];
    let output =
        worker_result("t1", grok_output(activity, 0, 0), &received(None, ""), None).expect("view");
    let entry = &output["grok"]["activity"]["summary"]["tail_entries"][0];
    let expected: Vec<&str> = path_refs[..20].to_vec();
    assert_eq!(
        entry["paths"],
        json!(expected),
        "the first twenty paths survive in order"
    );
    assert_eq!(entry["paths_omitted"], json!(1));
}

/// Blank errors and diagnostics carry no information: they never appear in
/// the summary as empty strings.
#[test]
fn blank_metadata_strings_are_filtered() {
    let mut obs = observation("abc\n", "", " x | 1 +\n 1 file changed\n", false);
    obs["head"]["error"] = json!("");
    obs["status"]["error"] = json!("real error first line\nsecond line");
    let output = worker_result(
        "t1",
        output_with_observations(obs.clone(), obs),
        &received(None, ""),
        None,
    )
    .expect("view");
    let errors = output["native"]["before"]["summary"]["errors"]
        .as_array()
        .expect("errors");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0], json!("real error first line"));

    let receipt = receipt(vec![owned(100, true)], Some(String::new()));
    let output = worker_result(
        "t1",
        output_with_receipt(receipt),
        &received(None, ""),
        None,
    )
    .expect("view");
    let summary = &output["native"]["ownership_receipt"]["summary"];
    assert_eq!(
        summary.get("diagnostic"),
        Some(&Value::Null),
        "an empty diagnostic is the explicit null, not a missing key"
    );
    assert!(summary.get("diagnostic_truncated").is_none());
}

/// Every folded pointer resolves in the REAL persisted delivery shape —
/// `serde_json::to_value` of a real `WorkTaskRecord` plus the top-level
/// `received` key — and reads back the exact original value.
#[test]
fn persisted_pointer_roundtrip_reads_back_exact_originals() {
    use crate::process::{OwnedProcess, OwnershipReceipt};
    use crate::project::ProjectIdentity;
    use crate::worker::candidate::CandidateState;
    use crate::worker::observation::{CommandObservation, GitObservation};
    use crate::worker::task::{CheckoutRecord, WorkTaskRecord, WorkTaskStatus};
    use crate::worker::{CheckoutMode, WorkRequest, WorkResult, WorkStatus, WorkerSession};

    // Real records agree with the received store: every backend outcome
    // final_message is the text the worker saved as the received one.
    let final_text = "终稿内容唯一";
    let progress_text = "流式进度若干行\n";
    let delivery_text = format!("{progress_text}{final_text}");
    let long_summary = "s".repeat(150 * 1024);

    let observation = |suffix: &str| GitObservation {
        head: CommandObservation {
            text: format!("head-{suffix}\n"),
            truncated: false,
            error: None,
        },
        status: CommandObservation {
            text: format!("M file-{suffix}\n?? new-{suffix}\n"),
            truncated: false,
            error: None,
        },
        diff_stat: CommandObservation {
            text: " file | 1 +\n 1 file changed, 1 insertion(+)\n".to_owned(),
            truncated: false,
            error: None,
        },
        attribution: "observed".into(),
    };
    let receipt_value = OwnershipReceipt {
        version: 1,
        token: "tok".into(),
        adapter_pid: 77,
        phase: "closed".into(),
        processes: vec![
            OwnedProcess {
                pid: 501,
                group: false,
                kind: "pi".into(),
                exited: true,
                start_token: Some("t".into()),
            },
            OwnedProcess {
                pid: 502,
                group: true,
                kind: "child".into(),
                exited: false,
                start_token: None,
            },
        ],
        diagnostic: None,
    };
    let pi = crate::worker::backend::pi::PiTaskRecord {
        outcome: Some(crate::worker::backend::pi::PiOutcome {
            cancelled_before_dispatch: false,
            termination: crate::worker::backend::pi::PiTermination::Returned,
            cancellation_requested: None,
            stop_reason: Some("end_turn".into()),
            native_outcome: "settled".into(),
            native_stop_reason: None,
            error: None,
            protocol_error: None,
            maintenance_errors: vec![],
            delivery: delivery_text.clone(),
            final_message: Some(final_text.into()),
            truncated: false,
            report_status: "valid".into(),
            report_error: None,
        }),
        before: Some(observation("pi-before")),
        after: Some(observation("pi-after")),
        ownership_receipt: Some(receipt_value),
        binding: Some(crate::worker::backend::pi::PiSessionBinding {
            identity: crate::config::workers::PiProfileIdentity {
                profile_id: "pi".into(),
                build_id: "build".into(),
                pi_command: std::path::PathBuf::from("/bin/pi"),
                agent_dir: std::path::PathBuf::from("/agent"),
                adapter_data_dir: std::path::PathBuf::from("/data"),
                pi_version: "1.0".into(),
            },
            external_session_id: "ext-1".into(),
            cwd: std::path::PathBuf::from("/repo"),
            session_file: std::path::PathBuf::from("/session.jsonl"),
            leaf_id: None,
        }),
        ..Default::default()
    };
    let claude = crate::worker::backend::claude::ClaudeTaskRecord {
        before: Some(observation("claude-before")),
        after: Some(observation("claude-after")),
        ..Default::default()
    };
    let codex = crate::worker::backend::codex::CodexTaskRecord {
        before: Some(observation("codex-before")),
        after: Some(observation("codex-after")),
        ..Default::default()
    };
    let antigravity = crate::worker::backend::antigravity::AntigravityTaskRecord {
        before: Some(observation("ag-before")),
        after: Some(observation("ag-after")),
        session_options: Some(json!({"models": ["a"], "modes": []})),
        ..Default::default()
    };
    let grok = crate::worker::backend::grok::GrokTaskRecord {
        outcome: Some(crate::worker::backend::grok::GrokOutcome {
            cancelled_before_dispatch: false,
            termination: crate::worker::backend::grok::GrokTermination::Returned,
            cancellation_requested: None,
            stop_reason: Some("end_turn".into()),
            cancellation_category: None,
            error: None,
            final_message: Some(final_text.into()),
            truncated: false,
        }),
        activity: vec![
            crate::worker::backend::grok::GrokActivity::Command {
                seq: 1,
                command: "cargo test".into(),
                exit_code: Some(0),
                timed_out: false,
                current_dir: "/repo".into(),
            },
            crate::worker::backend::grok::GrokActivity::Edit {
                seq: 2,
                paths: vec!["src/a.rs".into()],
            },
        ],
        activity_dropped: 4,
        activity_unparsed: 2,
        ..Default::default()
    };
    let generic = crate::worker::backend::generic::GenericTaskRecord {
        final_message: Some(final_text.into()),
        delivery: delivery_text.clone(),
        owned_processes: vec![OwnedProcess {
            pid: 601,
            group: false,
            kind: "pi".into(),
            exited: false,
            start_token: Some("s".into()),
        }],
        ..Default::default()
    };
    let result = WorkResult {
        task_id: "t1".into(),
        status: WorkStatus::Completed,
        summary: long_summary.clone(),
        session_id: uuid::Uuid::new_v4(),
        usage: None,
        changed_files: None,
        tests: None,
        remaining_issues: vec![],
        worktree_path: None,
    };
    let record = WorkTaskRecord {
        schema_version: crate::worker::task::WORK_TASK_SCHEMA_VERSION,
        task_id: "t1".into(),
        project: ProjectIdentity {
            root: std::path::PathBuf::from("/repo"),
            key: "k".repeat(64),
            display_name: "repo".into(),
            is_git: true,
        },
        owner_run_id: None,
        session_id: None,
        request: WorkRequest {
            worker_profile: Some("pi".into()),
            pi_operation: Default::default(),
            task_id: "t1".into(),
            prompt: "p".into(),
            cwd: std::path::PathBuf::from("/repo"),
            session_cwd: None,
            session: WorkerSession::New {
                session_id: uuid::Uuid::new_v4(),
            },
            checkout_mode: CheckoutMode::CurrentDirectory,
            baseline: None,
            system_prompt: None,
            rules_hash: None,
        },
        checkout: CheckoutRecord {
            mode: CheckoutMode::CurrentDirectory,
            path: None,
            branch: None,
        },
        status: WorkTaskStatus::Completed,
        attempt: 1,
        created_at_ms: 1,
        updated_at_ms: 2,
        last_result: Some(result.clone()),
        last_error: None,
        candidate: CandidateState::NotApplicable,
        backend: crate::worker::task::BackendField(None),
        process: None,
        stop_request: None,
        later_processes: vec![],
        delivered_rules_hash: None,
        invocation_end_proof: None,
    };
    // The domain record can only ever carry ONE backend; the view
    // coverage wants every backend slot populated, so the persisted
    // shape is patched with the six states directly — byte-identical
    // to what the legacy flat record serialized.
    let mut persisted = serde_json::to_value(&record).expect("record serializes");
    persisted["pi"] = serde_json::to_value(&pi).unwrap();
    persisted["generic"] = serde_json::to_value(&generic).unwrap();
    persisted["claude"] = serde_json::to_value(&claude).unwrap();
    persisted["codex"] = serde_json::to_value(&codex).unwrap();
    persisted["antigravity"] = serde_json::to_value(&antigravity).unwrap();
    persisted["grok"] = serde_json::to_value(&grok).unwrap();
    let received_json = json!({
        "final_message": final_text,
        "delivery": delivery_text,
        "observations": [],
        "events": []
    });
    persisted["received"] = received_json.clone();

    // The view input is the exact assembly of src/tool/work_agent.rs.
    let output_json = json!({
        "worker": serde_json::to_value(&result).unwrap(),
        "candidate": serde_json::to_value(&record.candidate).unwrap(),
        "native": serde_json::to_value(&pi).unwrap(),
        "generic": serde_json::to_value(&generic).unwrap(),
        "claude": serde_json::to_value(&claude).unwrap(),
        "codex": serde_json::to_value(&codex).unwrap(),
        "antigravity": serde_json::to_value(&antigravity).unwrap(),
        "grok": serde_json::to_value(&grok).unwrap(),
    });
    let pre_view = output_json.clone();
    let output = worker_result("t1", output_json, &received_json, Some(3000)).expect("view");

    // Walk every fold object (anything carrying original_ref+pointer) in
    // the view and prove its pointer reads the exact original bytes out of
    // the persisted shape.
    let mut checked: Vec<String> = Vec::new();
    fn visit(view_path: String, value: &Value, found: &mut Vec<(String, String)>) {
        if let Some(object) = value.as_object() {
            if let (Some(_), Some(pointer)) = (
                object.get("original_ref"),
                object.get("pointer").and_then(Value::as_str),
            ) {
                found.push((view_path.clone(), pointer.to_owned()));
            }
            for (key, child) in object {
                visit(format!("{view_path}/{key}"), child, found);
            }
        } else if let Some(items) = value.as_array() {
            for (index, child) in items.iter().enumerate() {
                let child_path = format!("{view_path}/{index}");
                visit(child_path, child, found);
            }
        }
    }
    let mut found = Vec::new();
    visit(String::new(), &output, &mut found);
    for (view_path, pointer) in found {
        let resolved = persisted
            .pointer(&pointer)
            .unwrap_or_else(|| panic!("pointer {pointer} of {view_path} resolves"));
        let original = pre_view
            .pointer(&view_path)
            .unwrap_or_else(|| panic!("pre-view value at {view_path}"));
        assert_eq!(
            resolved, original,
            "pointer {pointer} of {view_path} reads back the exact original value"
        );
        checked.push(format!("{view_path} -> {pointer}"));
    }
    for expected in [
        "/last_result/summary",
        "/pi/before",
        "/pi/after",
        "/pi/ownership_receipt",
        "/pi/binding",
        "/claude/before",
        "/claude/after",
        "/codex/before",
        "/codex/after",
        "/antigravity/before",
        "/antigravity/after",
        "/antigravity/session_options",
        "/grok/activity",
        "/generic/owned_processes",
        "/received/delivery",
        "/received/final_message",
    ] {
        assert!(
            checked.iter().any(|entry| entry.ends_with(expected)),
            "a fold object points at {expected}; checked: {checked:?}"
        );
    }
}

fn acp_backend(key: &str, outcome: Value) -> Value {
    let mut output = json!({
        "worker": {"task_id": "t1", "status": "needs_review", "summary": "s"},
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": null,
        "claude": null,
        "codex": null,
        "antigravity": null,
        "grok": null
    });
    output[key] = outcome;
    output
}

/// A real short-progress ACP run: the delivery exceeds the final by far
/// less than one kilobyte, termination returned, end_turn — no end_facts.
#[test]
fn p5_normal_short_acp_progress_has_no_end_facts() {
    let final_text = "done: all tests pass";
    let delivery = format!("progress step one\nprogress step two\n{final_text}");
    let output_json = acp_backend(
        "claude",
        json!({
            "outcome": {
                "termination": "returned",
                "stop_reason": "end_turn",
                "error": null,
                "protocol_error": null,
                "final_message": final_text,
                "delivery": delivery,
            }
        }),
    );
    let mut output_json = output_json;
    output_json["worker"]["summary"] = json!(final_text);
    output_json["worker"]["status"] = json!("completed");
    let output = worker_result(
        "t1",
        output_json,
        &received(Some(final_text), &delivery),
        None,
    )
    .expect("view");
    assert!(
        output.as_object().unwrap().get("end_facts").is_none(),
        "a normal short progress run stays silent"
    );
}

/// A codex timeout termination is an explicit abnormality: end_facts
/// names the backend, status and termination even with no error text.
#[test]
fn p5_end_facts_codex_timeout() {
    let output_json = acp_backend(
        "codex",
        json!({
            "outcome": {
                "termination": "timeout",
                "stop_reason": "end_turn",
                "error": null,
                "protocol_error": null,
                "final_message": "partial note",
                "delivery": "partial note",
            }
        }),
    );
    let output = worker_result(
        "t1",
        output_json,
        &received(Some("partial note"), "partial note"),
        None,
    )
    .expect("view");
    let facts = &output["end_facts"];
    assert_eq!(facts["backend"], json!("codex"));
    assert_eq!(facts["status"], json!("needs_review"));
    assert_eq!(facts["termination"], json!("timeout"));
    assert_eq!(facts["stop_reason"], json!("end_turn"));
    assert!(
        facts.get("reason").is_none(),
        "no error text exists, so no reason is fabricated: {facts}"
    );
}

/// A failed generic agent names generic_agent as its backend and its own
/// error text as the reason.
#[test]
fn p5_end_facts_generic_failed_names_generic_agent() {
    let output_json = acp_backend(
        "generic",
        json!({
            "termination": "failed",
            "delivery": "",
            "final_message": null,
            "error": "adapter died: exit status 2",
        }),
    );
    let mut output_json = output_json;
    output_json["worker"]["status"] = json!("failed");
    output_json["worker"]["summary"] = json!("");
    let output = worker_result("t1", output_json, &received(None, ""), None).expect("view");
    let facts = &output["end_facts"];
    assert_eq!(facts["backend"], json!("generic_agent"));
    assert_eq!(facts["status"], json!("failed"));
    assert_eq!(facts["termination"], json!("failed"));
    assert_eq!(facts["reason"], json!("adapter died: exit status 2"));
}

/// A known abnormal ACP stop reason is itself an abnormality and becomes
/// the reason verbatim when no error text exists.
#[test]
fn p5_end_facts_abnormal_stop_reason_max_tokens() {
    let output_json = acp_backend(
        "claude",
        json!({
            "outcome": {
                "termination": "returned",
                "stop_reason": "max_tokens",
                "error": null,
                "protocol_error": null,
                "final_message": "cut off mid answer",
                "delivery": "cut off mid answer",
            }
        }),
    );
    let output = worker_result(
        "t1",
        output_json,
        &received(Some("cut off mid answer"), "cut off mid answer"),
        None,
    )
    .expect("view");
    let facts = &output["end_facts"];
    assert_eq!(
        facts["backend"],
        json!("claude_code"),
        "the canonical backend name for claude is claude_code"
    );
    assert_eq!(facts["stop_reason"], json!("max_tokens"));
    assert_eq!(facts["reason"], json!("max_tokens"));
}

/// A Pi report error is an abnormality of its own even when the session
/// ended normally: end_turn stays a fact, never the reason.
#[test]
fn p5_end_facts_pi_report_error() {
    let output_json = acp_backend(
        "native",
        json!({
            "outcome": {
                "termination": "returned",
                "stop_reason": "end_turn",
                "native_stop_reason": "stop",
                "error": null,
                "protocol_error": null,
                "report_error": "report missing summary field",
                "final_message": null,
                "delivery": "",
            }
        }),
    );
    let output = worker_result("t1", output_json, &received(None, ""), None).expect("view");
    let facts = &output["end_facts"];
    assert_eq!(facts["backend"], json!("pi"));
    assert_eq!(facts["stop_reason"], json!("end_turn"));
    assert_eq!(facts["reason"], json!("report missing summary field"));
}

/// Workspace facts read the folded summaries: a head read error on one
/// side makes head_changed unknown, truncation on the other side is
/// reported, and error first lines ride along verbatim.
#[test]
fn p5_end_facts_workspace_unknown_on_head_error_and_truncation() {
    let mut before = observation("abc123\n", "M a\n", " a | 1 +\n 1 file changed\n", false);
    before["head"]["error"] = json!("git rev-parse failed\nmore detail");
    before["head"]["text"] = json!("");
    let after = observation("def456\n", "M a\nM b\n", " a | 1 +\n", true);
    let mut output_json = acp_backend(
        "claude",
        json!({
            "before": before,
            "after": after,
            "outcome": {
                "termination": "interrupted",
                "stop_reason": "end_turn",
                "error": null,
                "protocol_error": null,
                "final_message": "note",
                "delivery": "note",
            }
        }),
    );
    output_json["worker"]["summary"] = json!("note");
    let output =
        worker_result("t1", output_json, &received(Some("note"), "note"), None).expect("view");
    let workspace = &output["end_facts"]["workspace"];
    assert_eq!(workspace["head_changed"], json!("unknown"));
    assert_eq!(workspace["truncated"], json!(true));
    assert_eq!(workspace["status_lines"]["before"], json!(1));
    assert_eq!(workspace["status_lines"]["after"], json!(2));
    assert_eq!(workspace["errors"], json!(["git rev-parse failed"]));
}

/// Antigravity with truncated persistence keeps partial copies in both
/// stores: the received delivery is a 200-byte prefix, the bounded
/// outcome keeps the longer copy. The hidden-delivery measurement must
/// follow the longest-copy selection — delivery_bytes is the outcome
/// copy's length, so the kilobyte-plus of hidden progress fires
/// end_facts with a read_delivery read_with, instead of being swallowed
/// by the shorter received prefix.
#[test]
fn p5_antigravity_incomplete_hidden_delivery_measures_longest_copy() {
    let final_text = "final report: work complete";
    let progress = "progress line one two three\n".repeat(60);
    let outcome_delivery = format!("{progress}{final_text}");
    assert!(
        outcome_delivery
            .len()
            .saturating_sub(final_text.len().max(final_text.len()))
            >= 1024,
        "the fixture hides more than a kilobyte of progress"
    );
    let received_prefix = outcome_delivery[..200].to_owned();
    let output_json = json!({
        "worker": {"task_id": "t1", "status": "needs_review", "summary": final_text},
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": null,
        "claude": null,
        "codex": null,
        "antigravity": {
            "events_truncated": true,
            "outcome": {
                "final_message": final_text,
                "delivery": outcome_delivery,
                "truncated": false
            }
        },
        "grok": null
    });
    let received = json!({
        "final_message": final_text,
        "delivery": received_prefix,
        "observations": [],
        "events": []
    });
    let output = worker_result("t1", output_json, &received, None).expect("view");
    let facts = &output["end_facts"];
    assert!(
        facts.is_object(),
        "the hidden progress fires end_facts even though the received prefix is short: {output}"
    );
    assert_eq!(facts["backend"], json!("antigravity"));
    assert_eq!(
        facts["delivery"]["delivery_bytes"],
        json!(outcome_delivery.len()),
        "the measurement uses the longest surviving copy, not the 200-byte received prefix"
    );
    assert_eq!(
        facts["delivery"]["final_message_bytes"],
        json!(final_text.len())
    );
    assert_eq!(facts["delivery"]["summary_bytes"], json!(final_text.len()));
    assert_eq!(
        facts["delivery"]["read_with"],
        json!({"tool": "read_delivery", "arguments": {"task_id": "t1", "field": "delivery"}}),
        "read_delivery covers the antigravity outcome delivery copy"
    );
}

/// An empty received final_message is the ABSENCE of a final copy, not a
/// zero-length measurement: with truncated antigravity persistence the
/// outcome's final copy still speaks for final_message_bytes.
#[test]
fn p5_antigravity_empty_received_final_measures_outcome_copy() {
    let final_text = "final report: work complete";
    let progress = "progress line one two three\n".repeat(60);
    let outcome_delivery = format!("{progress}{final_text}");
    let output_json = json!({
        "worker": {"task_id": "t1", "status": "needs_review", "summary": final_text},
        "candidate": {"state": "not_applicable"},
        "native": null,
        "generic": null,
        "claude": null,
        "codex": null,
        "antigravity": {
            "events_truncated": true,
            "outcome": {
                "final_message": final_text,
                "delivery": outcome_delivery,
                "truncated": false
            }
        },
        "grok": null
    });
    let received = json!({
        "final_message": "",
        "delivery": "",
        "observations": [],
        "events": []
    });
    let output = worker_result("t1", output_json, &received, None).expect("view");
    let facts = &output["end_facts"];
    assert!(
        facts.is_object(),
        "the hidden progress fires end_facts: {output}"
    );
    assert_eq!(
        facts["delivery"]["final_message_bytes"],
        json!(final_text.len()),
        "an empty received final_message must not measure as the final copy"
    );
    assert_eq!(
        facts["delivery"]["delivery_bytes"],
        json!(outcome_delivery.len())
    );
}
