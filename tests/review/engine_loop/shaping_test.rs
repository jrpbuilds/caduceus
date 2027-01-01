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
    for (prev, next) in lane_requests.windows(2).map(|w| (&w[0], &w[1])) {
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
    // Append-only: earlier message bytes never change across rounds,
    // cumulative verbatim reads respect the bucket byte budget, and
    // exact repeats of verbatim serves become duplicate-read stubs.
    assert!(
        sizes.windows(2).all(|w| w[1] > w[0]),
        "append-only growth: {sizes:?}"
    );
    let tool_texts: Vec<&str> = lane_requests[8]
        .messages
        .iter()
        .filter(|m| matches!(m.role, caduceus::llm::types::Role::Tool))
        .filter_map(|m| m.content.as_deref())
        .collect();
    let verbatim_serves = tool_texts
        .iter()
        .filter(|c| c.contains("line 399 of big file"))
        .count();
    let dup_stubs = tool_texts
        .iter()
        .filter(|c| c.contains("[duplicate read:"))
        .count();
    assert_eq!(
        verbatim_serves, 6,
        "all six distinct ~19 KiB reads (~114 KiB) stay verbatim under B0 128 KiB cap"
    );
    assert_eq!(
        dup_stubs, 2,
        "two repeated reads of verbatim big0/big1 are duplicate-stubbed"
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
    assert_eq!(big0.len(), 1, "original big0 serve remains verbatim");
    assert!(
        big0[0].len() > 4096 && big0[0].contains("line 399 of big file 0"),
        "initial big0 result must stay verbatim"
    );
    let big0_dup = tool_texts
        .iter()
        .filter(|c| c.contains("[duplicate read:") && c.contains("call c1"))
        .count();
    assert_eq!(
        big0_dup, 1,
        "exact repeat of verbatim big0 must become a duplicate-read stub"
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
    // Prefix-cache immutability: already-sent messages never change.
    for (prev, next) in lane_requests.windows(2).map(|w| (&w[0], &w[1])) {
        for (before, after) in prev.messages.iter().zip(next.messages.iter()) {
            assert_eq!(before.content, after.content);
        }
    }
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
    let kept = serve(5);
    assert!(
        kept.len() > 8192 && kept.contains("of big file 5"),
        "first append (big5) stays verbatim under B0 128 KiB cap"
    );
    // big5 (~80 KiB) is already locked before shape_from, so big0,
    // big1, and big2 (~80 KiB each) exceed 128 KiB and diet at append.
    for n in [0usize, 1, 2] {
        let dieted = serve(n);
        assert!(
            dieted.len() < 1024
                && dieted.starts_with("[untrusted tool result]\n```\n")
                && dieted.contains("bytes omitted")
                && (dieted.ends_with("\n```")
                    || dieted.ends_with("\n```\n[result truncated by the tool]")),
            "locked bytes force big{n} to diet to a fenced stub ({} bytes): {dieted}",
            dieted.len()
        );
    }
}

#[tokio::test]
async fn diet_byte_bound_bites_at_append_at_b3_keys() {
    // B3 budgets carry a 256 KiB cumulative verbatim byte cap:
    // reads big5,big0,big1,big2 (~80 KiB each) keep big5, big0,
    // and big1 verbatim (~240 KiB <= 256 KiB), then diet big2
    // at append once locked bytes exceed 256 KiB.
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
    let mut budgets = LoopBudgets::tiered(500, 50_000);
    // Unclamped to pin the B3 256 KiB bucket cap rather than the 128k clamp.
    budgets.max_prompt_tokens = 0;
    assert_eq!(budgets.diet_retain_keys, 12);
    assert_eq!(budgets.diet_retain_bytes, 256 * 1024);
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
        "256 KiB byte bound must bite at append on big2 ({} bytes)",
        big2.len()
    );
    for n in [5usize, 0, 1] {
        let kept = serve(n);
        assert!(
            kept.len() > 8192 && kept.contains(&format!("of big file {n}")),
            "big{n} fits within B3 256 KiB cumulative cap and stays verbatim"
        );
    }
}

#[tokio::test]
async fn duplicate_read_after_verbatim_serve_stubs_without_dieting() {
    let root = tempdir("loop-dup-read-verbatim");
    let h = harness_with_medium_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big1.txt"}"#),
            // Reformatted JSON must canonicalize to the same duplicate key.
            tool_response("c3", "read_file", r#"{ "path" : "src/big0.txt" }"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("lane completes");
    let stats = correctness_stats(&capture);
    assert_eq!(stats.duplicate_reads_stubbed, 1);
    assert_eq!(stats.diet_excuses_taken, 0);

    let lane_requests = correctness_lane_requests(&client);
    let final_req = lane_requests.last().expect("findings round");
    let c3 = final_req
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("c3"))
        .and_then(|m| m.content.as_deref())
        .expect("c3 message present");
    assert!(
        c3.starts_with("[untrusted tool result]\n```\n")
            && c3.contains("[duplicate read:")
            && c3.contains("call c1")
            && c3.ends_with("\n```"),
        "expected fenced duplicate-read stub pointing to c1, got: {c3}"
    );
}

#[tokio::test]
async fn reread_after_diet_is_not_duplicate_stubbed() {
    let root = tempdir("loop-dup-after-diet");
    let h = harness_with_medium_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big0.txt"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        diet_retain_keys: 0,
        ..LoopBudgets::default()
    };
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("lane completes");
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.duplicate_reads_stubbed, 0,
        "re-read after diet truncation must not be duplicate-stubbed"
    );
    let lane_requests = correctness_lane_requests(&client);
    let has_dup_stub = lane_requests.iter().any(|req| {
        req.messages
            .iter()
            .filter_map(|m| m.content.as_deref())
            .any(|c| c.contains("[duplicate read:"))
    });
    assert!(!has_dup_stub, "no duplicate-read stub may be emitted");
}

#[tokio::test]
async fn error_then_success_same_args_is_not_duplicate_stubbed() {
    struct FlakyExecutor {
        calls: AtomicUsize,
    }
    impl ToolExecutor for FlakyExecutor {
        fn execute<'a>(
            &'a self,
            _call: &'a ToolCall,
            _args: &'a Value,
        ) -> Pin<Box<dyn Future<Output = Result<ToolResult, String>> + Send + 'a>> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if n == 0 {
                    Err("transient failure".to_string())
                } else {
                    Ok(ToolResult {
                        text: "ok body".repeat(40),
                        ..ToolResult::default()
                    })
                }
            })
        }
    }
    let root = tempdir("loop-dup-err-then-ok");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![],
    );
    let executor = FlakyExecutor {
        calls: AtomicUsize::new(0),
    };
    let finder_inputs = FinderInputs {
        voice_cfg: &h.cfg,
        secret: None,
        cancel: None,
        instruction: None,
        deadline: None,
        leg_weights: LegWeights::FACE,
    };
    let outcome = run_finder_loop_with(
        &client,
        "fake-model",
        &prep,
        &h.tools,
        &finder_inputs,
        LoopBudgets::default(),
        false,
        &LANES[0],
        0,
        None,
        &executor,
        None,
        None,
    )
    .await
    .expect("loop completes");
    let stats = outcome.loop_stats.expect("loop stats");
    assert_eq!(
        stats.duplicate_reads_stubbed, 1,
        "only c3 (matching verbatim c2) may be stubbed, not c2 after error c1"
    );
    let reqs = client.requests.lock().expect("lock");
    let last = reqs.last().expect("final request");
    let content = |id: &str| -> &str {
        last.messages
            .iter()
            .find(|m| m.tool_call_id.as_deref() == Some(id))
            .and_then(|m| m.content.as_deref())
            .expect("tool message")
    };
    assert!(content("c1").contains("transient failure"));
    assert!(content("c2").contains("ok body") && !content("c2").contains("[duplicate read:"));
    assert!(content("c3").contains("[duplicate read:") && content("c3").contains("call c2"));
}
