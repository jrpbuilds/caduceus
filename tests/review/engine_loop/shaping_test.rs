use super::*;

/// Medium variant: 400 short lines per file, so a
/// served read is ~19 KiB numbered — several fit under the
/// diet byte bound while the count cap still binds.
async fn harness_with_medium_files(root: &Path) -> Harness {
    harness_with_big_files_inner(root, false, 400, 0, false).await
}

#[tokio::test]
async fn history_shaping_is_append_only() {
    // Append-only candidate (supersedes the plateau pin):
    // prompt construction never mutates earlier bytes — tool
    // results are shaped in final form at first append and
    // every round's request extends the previous request's
    // prefix. Eight reads (six distinct files, then two
    // repeats) assert the append-only property directly on
    // the wire requests.
    let root = tempdir("loop-diet");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut queue: Vec<ChatResponse> = (0..6)
        .map(|i| {
            tool_response(
                &format!("c{i}"),
                "read_file",
                &format!("{{\"path\":\"src/big{i}.txt\"}}"),
            )
        })
        .collect();
    queue.push(tool_response(
        "c6",
        "read_file",
        r#"{"path":"src/big0.txt"}"#,
    ));
    queue.push(tool_response(
        "c7",
        "read_file",
        r#"{"path":"src/big1.txt"}"#,
    ));
    queue.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(queue, vec![], vec![], vec![verifier_confirmed()]);
    let budgets = LoopBudgets {
        max_rounds: 16,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("dieted completion succeeds");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "finding survives the dieted loop");
    let requests = client.requests.lock().expect("lock");
    let lane_requests: Vec<&ChatRequest> = requests
        .iter()
        .filter(|r| {
            r.tool_choice.as_deref() == Some("auto") && client.route(r).finder_index() == Some(0)
        })
        .collect();
    assert_eq!(
        lane_requests.len(),
        9,
        "eight tool rounds plus the findings round"
    );
    let size = |r: &ChatRequest| -> usize {
        r.messages
            .iter()
            .map(|m| {
                m.content.as_deref().map(str::len).unwrap_or(0)
                    + m.tool_calls.as_ref().map_or(0, |calls| {
                        calls.iter().map(|c| c.arguments.len()).sum::<usize>()
                    })
            })
            .sum()
    };
    let sizes: Vec<usize> = lane_requests.iter().map(|r| size(r)).collect();
    assert!(
        sizes[1] - sizes[0] > 8192,
        "early growth is undieted (measurement sanity)"
    );
    // Append-only: each round's request extends the
    // previous round's prefix byte-for-byte — earlier
    // messages never mutate, only appends grow the prompt.
    for (prev, next) in lane_requests.windows(2).map(|w| (w[0], w[1])) {
        assert!(
            next.messages.len() >= prev.messages.len(),
            "requests only append messages"
        );
        for (before, after) in prev.messages.iter().zip(next.messages.iter()) {
            assert_eq!(
                before.content, after.content,
                "already-sent message bytes must never change between rounds"
            );
            assert_eq!(before.role, after.role);
            assert_eq!(before.tool_call_id, after.tool_call_id);
        }
    }
    // Growth is exactly the appended serves: sizes strictly
    // increase while all eight verbatim serves ride along.
    assert!(
        sizes.windows(2).all(|w| w[1] > w[0]),
        "append-only growth: {sizes:?}"
    );
    let verbatim_serves = lane_requests[8]
        .messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .filter(|c| c.contains("line 399 of big file"))
        .count();
    assert_eq!(
        verbatim_serves, 8,
        "all eight read serves stay verbatim in history"
    );
}

#[tokio::test]
async fn diet_restores_closing_fence_before_forced_final() {
    // Fence split: the diet truncates inside the
    // fenced body and writes the wrapper back closed, so the
    // forced-final instruction that follows the tool results
    // sits OUTSIDE the untrusted body on the wire.
    let root = tempdir("loop-diet-fence");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut queue: Vec<ChatResponse> = (0..6)
        .map(|i| {
            tool_response(
                &format!("c{i}"),
                "read_file",
                &format!("{{\"path\":\"src/big{i}.txt\"}}"),
            )
        })
        .collect();
    // Seventh read repeats big0. Zero retention (append-only
    // shaping seam): every result diets at append, so a
    // dieted serve is guaranteed on the wire without relying
    // on eviction timing.
    queue.push(tool_response(
        "c6",
        "read_file",
        r#"{"path":"src/big0.txt"}"#,
    ));
    queue.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(queue, vec![], vec![], vec![verifier_confirmed()]);
    // Seven tool rounds exhaust the budget; the findings then
    // come from the B9 forced-final call (tool_choice none).
    let budgets = LoopBudgets {
        max_rounds: 7,
        diet_retain_keys: 0,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("dieted loop completes via forced final");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "finding survives forced final");

    let requests = client.requests.lock().expect("lock");
    let final_req = requests
        .iter()
        .find(|r| r.tool_choice.as_deref() == Some("none"))
        .expect("forced-final request must exist");
    let dieted = final_req
        .messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("bytes omitted"))
        .expect("a dieted tool result must reach the forced-final request");
    // The closing fence is restored after the marker, inside
    // the same message — the old whole-message cut left the
    // fence open for every retained result over the cap.
    let marker_at = dieted.find("bytes omitted").expect("marker position");
    let fence_at = dieted[marker_at..]
        .find("\n```")
        .map(|i| i + marker_at)
        .expect("closing fence must follow the diet marker");
    assert!(fence_at > marker_at, "fence closes after the marker text");
    // Only the tool's own truncated note may follow the
    // closing fence (read_file caps these big files).
    let after_fence = &dieted[fence_at + "\n```".len()..];
    assert!(
        after_fence.is_empty() || after_fence == "\n[result truncated by the tool]",
        "only the tool truncated note may follow the closing fence"
    );
    // The forced-final instruction begins only after the whole
    // dieted message (closing fence included) on the wire.
    let joined = final_req
        .messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .collect::<Vec<_>>()
        .join("\n");
    let dieted_at = joined.find(dieted).expect("dieted message on the wire");
    let forced_at = joined
        .find("Tool budget exhausted. Emit your findings now")
        .expect("forced-final instruction on the wire");
    assert!(
        forced_at > dieted_at + dieted.len(),
        "forced-final instruction must sit outside the dieted tool body"
    );
}

#[tokio::test]
async fn diet_truncates_body_containing_marker_text() {
    // Marker bypass: a tool body that itself contains
    // the diet-marker prefix must still be truncated when
    // shaped — the marker is an output annotation only, never
    // an input signal. Zero-retention budgets (append-only
    // shaping seam) diet every result at append, big0 first.
    let root = tempdir("loop-diet-marker");
    let h = harness_with_big_files_inner(&root, true, 1200, 0, false).await;
    let prep = prep_for(&h).await;
    let queue: Vec<ChatResponse> = (0..6)
        .map(|i| {
            tool_response(
                &format!("c{i}"),
                "read_file",
                &format!("{{\"path\":\"src/big{i}.txt\"}}"),
            )
        })
        .chain(std::iter::once(json_response(FINDING_JSON)))
        .collect();
    let client = FakeClient::laned(queue, vec![], vec![], vec![verifier_confirmed()]);
    let budgets = LoopBudgets {
        max_rounds: 16,
        diet_retain_keys: 0,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("dieted loop completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "finding survives the diet");

    let requests = client.requests.lock().expect("lock");
    let lane_requests: Vec<&ChatRequest> = requests
        .iter()
        .filter(|r| {
            r.tool_choice.as_deref() == Some("auto") && client.route(r).finder_index() == Some(0)
        })
        .collect();
    assert_eq!(
        lane_requests.len(),
        7,
        "six tool rounds plus the findings round"
    );
    // In the findings round the marker-bearing big0 result has
    // fallen out of the retain window: it must arrive dieted
    // (small, diet marker present from the diet itself, fence
    // closed) even though its own text contains the marker.
    let findings_round = lane_requests[6];
    let big0 = findings_round
        .messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("line 0 of big file 0"))
        .expect("big0 tool result must still be in history");
    assert!(
        big0.len() < 1024,
        "marker-bearing body must still be truncated (was {} bytes)",
        big0.len()
    );
    assert!(
        big0.contains("bytes omitted"),
        "diet output marker must annotate the truncated body"
    );
    // Closing fence restored after the diet marker; only the
    // tool's own truncated note may follow it.
    let marker_at = big0.find("bytes omitted").expect("diet marker position");
    let fence_at = big0[marker_at..]
        .find("\n```")
        .map(|i| i + marker_at)
        .expect("closing fence must follow the diet marker");
    let after_fence = &big0[fence_at + "\n```".len()..];
    assert!(
        after_fence.is_empty() || after_fence == "\n[result truncated by the tool]",
        "only the tool truncated note may follow the closing fence"
    );
}

#[tokio::test]
async fn diet_coverage_keeps_newest_per_path_full() {
    // Retention is per distinct path, not plain
    // recency. Reads f0,f1,f0,f2,f3: newest-per-path f0, f1,
    // f2, f3 all stay verbatim — under the old newest-3
    // recency window f1 would have been truncated and invited
    // a re-read. Append-only candidate (append-only shaping): the
    // older f0 serve also stays verbatim — it was kept at its
    // append and already-sent bytes are never rewritten.
    let root = tempdir("loop-diet-coverage");
    let h = harness_with_medium_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big1.txt"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/big2.txt"}"#),
            tool_response("c5", "read_file", r#"{"path":"src/big3.txt"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("coverage diet lane completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "finding survives the diet");

    let lane_requests = correctness_lane_requests(&client);
    let findings_round = lane_requests.last().expect("findings round");
    let tool_texts: Vec<&str> = findings_round
        .messages
        .iter()
        .filter(|m| matches!(m.role, caduceus::llm::types::Role::Tool))
        .filter_map(|m| m.content.as_deref())
        .collect();
    let big0: Vec<&&str> = tool_texts
        .iter()
        .filter(|c| c.contains("line 0 of big file 0"))
        .collect();
    assert_eq!(big0.len(), 2, "both big0 serves remain in history");
    assert!(
        big0.iter()
            .any(|c| c.len() > 4096 && c.contains("line 399 of big file 0")),
        "newest big0 result must stay verbatim"
    );
    assert!(
        big0.iter()
            .all(|c| c.len() > 4096 && c.contains("line 399 of big file 0")),
        "append-only shaping: both big0 serves stay verbatim, \
         already-sent results are never rewritten"
    );
    let big1 = tool_texts
        .iter()
        .find(|c| c.contains("line 0 of big file 1"))
        .expect("big1 result in history");
    assert!(
        big1.len() > 4096 && big1.contains("line 399 of big file 1"),
        "big1 must stay verbatim under coverage retention (recency-3 would diet it)"
    );
}

#[tokio::test]
async fn diet_retention_keys_scale_with_bucket_b1() {
    // Bucket-scaled retention: six distinct small reads under
    // B1 budgets (8 retained keys, 80 KiB byte bound) all stay
    // verbatim — under the old flat cap of five the oldest
    // (big0) would diet. Twin of
    // `diet_coverage_keeps_newest_per_path_full` (default/B0
    // budgets).
    let root = tempdir("loop-diet-coverage-b1");
    let h = harness_with_small_files(&root).await;
    let prep = prep_for(&h).await;
    let queue: Vec<ChatResponse> = (0..6)
        .map(|i| {
            tool_response(
                &format!("c{i}"),
                "read_file",
                &format!("{{\"path\":\"src/big{i}.txt\"}}"),
            )
        })
        .chain(std::iter::once(json_response(FINDING_JSON)))
        .collect();
    let client = FakeClient::laned(queue, vec![], vec![], vec![verifier_confirmed()]);
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::tiered(15, 1500)),
    )
    .await
    .expect("B1 coverage diet lane completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "finding survives the diet");

    let lane_requests = correctness_lane_requests(&client);
    let findings_round = lane_requests.last().expect("findings round");
    let tool_texts: Vec<&str> = findings_round
        .messages
        .iter()
        .filter(|m| matches!(m.role, caduceus::llm::types::Role::Tool))
        .filter_map(|m| m.content.as_deref())
        .collect();
    assert!(
        !tool_texts.iter().any(|c| c.contains("bytes omitted")),
        "no result diets under B1 keys=8 within the byte bound"
    );
    let big0 = tool_texts
        .iter()
        .find(|c| c.contains("line 0 of big file 0"))
        .expect("big0 result in history");
    assert!(
        big0.len() > 4096 && big0.contains("line 199 of big file 0"),
        "oldest distinct result must stay verbatim under B1 retention keys"
    );
}

#[tokio::test]
async fn diet_keeps_priority_paths_verbatim_over_newer_low_priority() {
    // L2 S4: within the retain budget, prep priority order wins
    // over recency. Reads run big5 (top priority) first through
    // big0 (lowest priority) last; under B0 retention (5 keys)
    // recency alone would diet big5 and keep big0 — priority
    // retention must invert that.
    let root = tempdir("loop-diet-priority");
    let h = harness_with_medium_files(&root).await;
    let mut prep = prep_for(&h).await;
    // The fixture's own diff touches only main.rs (which the
    // scripted finding cites); append the big files in priority
    // order (big5 first) so diet ranks come from prep order.
    prep.changed_files.extend((0..6).rev().map(|n| ChangedFile {
        path: format!("src/big{n}.txt"),
        orig_path: None,
        status: 'M',
        diff: "@@ -0,0 +1 @@\n+x\n".to_string(),
        added_lines: Vec::new(),
    }));
    let queue: Vec<ChatResponse> = (0..6)
        .map(|i| {
            let n = 5 - i;
            tool_response(
                &format!("c{i}"),
                "read_file",
                &format!("{{\"path\":\"src/big{n}.txt\"}}"),
            )
        })
        .chain(std::iter::once(json_response(FINDING_JSON)))
        .collect();
    let client = FakeClient::laned(queue, vec![], vec![], vec![verifier_confirmed()]);
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("priority diet lane completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "finding survives the diet");

    let lane_requests = correctness_lane_requests(&client);
    let findings_round = lane_requests.last().expect("findings round");
    let tool_texts: Vec<&str> = findings_round
        .messages
        .iter()
        .filter(|m| matches!(m.role, caduceus::llm::types::Role::Tool))
        .filter_map(|m| m.content.as_deref())
        .collect();
    let big5 = tool_texts
        .iter()
        .find(|c| c.contains("line 0 of big file 5"))
        .expect("big5 result in history");
    assert!(
        big5.len() > 4096 && big5.contains("line 399 of big file 5"),
        "top-priority oldest read must stay verbatim (len {})",
        big5.len()
    );
    let big0 = tool_texts
        .iter()
        .find(|c| c.contains("line 0 of big file 0"))
        .expect("big0 result in history");
    assert!(
        big0.len() < 1024 && big0.contains("bytes omitted"),
        "lowest-priority newest read must diet (len {})",
        big0.len()
    );
}

#[tokio::test]
async fn diet_byte_bound_bites_at_append_under_shaping() {
    // Append-only candidate shaping (supersedes the
    // retained-set byte-bound pin) at the 80 KiB bound:
    // winner selection still fills the bound by prep
    // priority, but the truncation applies at append — a
    // low-priority result appended after the bound fills
    // diets immediately, while earlier appends that later
    // lose their slot stay verbatim (already-sent bytes
    // never rewrite). Reads run big5,big0,big1,big2
    // (~69 KiB served each, prep ranks big0 first): big0
    // alone fills the 80 KiB bound, so big1 and big2 diet
    // at append; big5 loses its slot at big0's append yet
    // must ride verbatim to the final round.
    let root = tempdir("loop-diet-byte-bound");
    let h = harness_with_changed_wide_files(&root).await;
    let prep = prep_for(&h).await;
    let queue: Vec<ChatResponse> = [5usize, 0, 1, 2]
        .iter()
        .enumerate()
        .map(|(round, &i)| {
            tool_response(
                &format!("c{}", round + 1),
                "read_file",
                &format!("{{\"path\":\"src/big{i}.txt\"}}"),
            )
        })
        .chain(std::iter::once(json_response(FINDING_JSON)))
        .collect();
    let client = FakeClient::laned(queue, vec![], vec![], vec![verifier_confirmed()]);
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("byte-bound diet lane completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "finding survives the diet");

    let lane_requests = correctness_lane_requests(&client);
    let findings_round = lane_requests.last().expect("findings round");
    let tool_texts: Vec<&str> = findings_round
        .messages
        .iter()
        .filter(|m| matches!(m.role, caduceus::llm::types::Role::Tool))
        .filter_map(|m| m.content.as_deref())
        .collect();
    let serve = |n: usize| -> &str {
        tool_texts
            .iter()
            .find(|c| c.contains(&format!("line 0 of big file {n}")))
            .unwrap_or_else(|| panic!("big{n} serve must be in history"))
    };
    for n in [1usize, 2] {
        let dieted = serve(n);
        assert!(
            dieted.len() < 1024 && dieted.contains("bytes omitted"),
            "byte bound bites at append: big{n} diets immediately ({} bytes)",
            dieted.len()
        );
    }
    for n in [0usize, 5] {
        let kept = serve(n);
        assert!(
            kept.len() > 8192 && kept.contains(&format!("of big file {n}")),
            "big{n} appended within/at the bound stays verbatim \
             (big5 keeps its append form despite later slot loss)"
        );
    }
}

#[tokio::test]
async fn diet_byte_bound_bites_at_append_at_b3_keys() {
    // Bucket-scaled keys must not unbind the byte bound at
    // append: reads big5,big0,big1,big2 (~69 KiB each) under
    // B3 budgets (12 retained keys) still diet big1/big2
    // at append once big0 fills the 80 KiB bound by prep
    // priority. Twin of
    // `diet_byte_bound_bites_at_append_under_shaping`
    // (default budgets).
    let root = tempdir("loop-diet-byte-bound-b3");
    let h = harness_with_changed_wide_files(&root).await;
    let prep = prep_for(&h).await;
    let queue: Vec<ChatResponse> = [5usize, 0, 1, 2]
        .iter()
        .enumerate()
        .map(|(round, &i)| {
            tool_response(
                &format!("c{}", round + 1),
                "read_file",
                &format!("{{\"path\":\"src/big{i}.txt\"}}"),
            )
        })
        .chain(std::iter::once(json_response(FINDING_JSON)))
        .collect();
    let client = FakeClient::laned(queue, vec![], vec![], vec![verifier_confirmed()]);
    let budgets = LoopBudgets::tiered(500, 50_000);
    assert_eq!(budgets.diet_retain_keys, 12);
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("B3 byte-bound diet lane completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "finding survives the diet");

    let lane_requests = correctness_lane_requests(&client);
    let findings_round = lane_requests.last().expect("findings round");
    let tool_texts: Vec<&str> = findings_round
        .messages
        .iter()
        .filter(|m| matches!(m.role, caduceus::llm::types::Role::Tool))
        .filter_map(|m| m.content.as_deref())
        .collect();
    let serve = |n: usize| -> &str {
        tool_texts
            .iter()
            .find(|c| c.contains(&format!("line 0 of big file {n}")))
            .unwrap_or_else(|| panic!("big{n} serve must be in history"))
    };
    let big2 = serve(2);
    assert!(
        big2.len() < 1024 && big2.contains("bytes omitted"),
        "80 KiB byte bound must still bite at append under B3 keys=12 ({} bytes)",
        big2.len()
    );
    let big1 = serve(1);
    assert!(
        big1.len() < 1024 && big1.contains("bytes omitted"),
        "80 KiB bound already filled by big0 must diet big1 at append ({} bytes)",
        big1.len()
    );
    for n in [0usize, 5] {
        let kept = serve(n);
        assert!(
            kept.len() > 8192 && kept.contains(&format!("of big file {n}")),
            "big{n} stays verbatim under append-only shaping at B3"
        );
    }
}
