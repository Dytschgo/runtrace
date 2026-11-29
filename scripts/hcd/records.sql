-- Current records for one contiguous batch of synthetic thread histories.
WITH threads AS (
    SELECT i AS thread_no, 'thread-' || i AS thread_id,
           'project-' || IF(i % 5 < 3, (i // 5 + getvariable('seed')) % least(20, getvariable('projects')),
                            (i // 5 * 17 + getvariable('seed')) % getvariable('projects')) AS project_id,
           (i // 7 + getvariable('seed')) % 4 AS model_no,
           to_timestamp(getvariable('epoch') -
             IF(i < getvariable('cold_threads'),
                31 * 86400 + (getvariable('cold_threads') - i - 1) * 89 * 86400 // greatest(1, getvariable('cold_threads')),
                900 + (getvariable('threads') - i - 1) * 29 * 86400 // greatest(1, getvariable('threads') - getvariable('cold_threads')))) AS started
    FROM range(getvariable('first')::BIGINT, getvariable('last')::BIGINT) AS ns(i)
), entities AS (
    SELECT *, 0 AS turn_no, 'thread' AS kind, 0 AS item FROM threads
    UNION ALL
    SELECT t.*, turn_no, kind, item
    FROM threads t CROSS JOIN range(4) r(turn_no)
    CROSS JOIN (VALUES ('run', 0), ('model_turn', 1), ('prompt', 2), ('answer', 3),
                       ('tool', 4), ('tool', 5), ('tool', 6), ('tool', 7), ('agent', 8)) k(kind, item)
    WHERE kind <> 'agent' OR turn_no = 2
), attributed AS (
    SELECT *, IF(kind = 'thread', '', thread_id || '-run-' || turn_no) AS run_id,
           ['gpt-5.4', 'claude-sonnet-4-6', 'grok-4', 'gpt-5.3-codex'][model_no + 1] AS model,
           ['openai', 'anthropic', 'xai', 'openai'][model_no + 1] AS provider,
           ['codex', 'claudeAgent', 'grok', 'codex'][model_no + 1] AS harness,
           CASE WHEN (thread_no + turn_no) % 40 = 0 THEN 'cancelled'
                WHEN (thread_no + turn_no) % 11 = 0 THEN 'failed' ELSE 'completed' END AS status,
           started + (turn_no * 180 + item * 5) * INTERVAL 1 SECOND AS occurred,
           CASE WHEN kind = 'tool' THEN ['exec_command', 'read_file', 'apply_patch', 'search'][item - 3] END AS tool_name,
           CASE WHEN kind = 'tool' THEN ['shell', 'filesystem', 'filesystem', 'search'][item - 3] END AS tool_category,
           CASE WHEN kind IN ('tool', 'run', 'model_turn', 'agent') THEN 25 + (thread_no * 31 + item * 17) % 12000 END AS duration_ms,
           CASE WHEN kind IN ('prompt', 'answer', 'tool', 'agent') THEN
             'Synthetic ' || kind || ' ' || thread_no || ' ' ||
             ['parser', 'migration', 'build', 'routing', 'storage', 'dashboard', 'review'][((thread_no + item) % 7) + 1] || '. ' ||
             repeat('Checked the fixture, summarized the expected result, and recorded the sample. ', 1 + (thread_no + item) % 10)
           END AS content,
           CASE WHEN kind = 'model_turn' THEN 200 + thread_no % 6000 END AS input_tokens,
           CASE WHEN kind = 'model_turn' THEN 200 + thread_no % 850 END AS output_tokens
    FROM entities
), payloads AS (
    SELECT *, CASE kind WHEN 'thread' THEN thread_id WHEN 'run' THEN run_id
                        WHEN 'tool' THEN run_id || '-tool-' || (item - 4) ELSE run_id || '-' || kind END AS source_id,
           strftime(occurred, '%Y-%m-%dT%H:%M:%S.000Z') AS occurred_at,
           input_tokens + output_tokens AS total_tokens,
           CASE kind WHEN 'thread' THEN 5 - (thread_no < getvariable('projects') + 1)::INTEGER
                     WHEN 'run' THEN 4 WHEN 'model_turn' THEN 2 WHEN 'prompt' THEN 1
                     WHEN 'answer' THEN 4 ELSE 3 END AS revisions,
           CASE kind
             WHEN 'thread' THEN json_object('title', 'Synthetic thread ' || thread_no, 'model', model,
                   'provider', provider, 'provider_instance', harness, 'root_thread_id', thread_id, 'depth', 0)
             WHEN 'run' THEN json_object('requested_model', model, 'status', status, 'provider', provider,
                   'provider_instance', harness, 'ordinal', turn_no + 1, 'duration_ms', duration_ms,
                   'prompt_id', run_id || '-prompt')
             WHEN 'model_turn' THEN json_object('model', model, 'resolved_model', model, 'status', status,
                   'provider', provider, 'provider_instance', harness, 'duration_ms', duration_ms,
                   'input_tokens', input_tokens, 'cached_input_tokens', input_tokens // 3,
                   'output_tokens', output_tokens, 'reasoning_tokens', output_tokens // 3,
                   'total_tokens', input_tokens + output_tokens, 'usage_status', 'complete',
                   'usage_scope', 'provider_turn', 'usage_source', 'provider_turn', 'has_subagents', turn_no = 2)
             WHEN 'tool' THEN json_object('model', model, 'status', status, 'tool_name', tool_name,
                   'tool_category', tool_category, 'duration_ms', duration_ms,
                   'exit_code', IF(tool_category = 'shell', (status <> 'completed')::BIGINT, NULL))
             WHEN 'agent' THEN json_object('model', model, 'status', status, 'agent_type', 'reviewer',
                   'duration_ms', duration_ms, 'parent_run_id', run_id)
             ELSE json_object('model', model, 'status', status, 'source_message_id', run_id || '-' || kind,
                   'prompt_id', run_id || '-prompt', 'prompt_type', IF(turn_no = 0, 'primary', 'follow_up'))
           END AS metadata
    FROM attributed
), docs AS (
    SELECT *, json_merge_patch(metadata, json_object('content_redacted', content)) AS original,
           IF(occurred < to_timestamp(getvariable('epoch') - 90 * 86400), NULL, content) AS retained
    FROM payloads
)
SELECT thread_no, revisions,
       sha256('synthetic' || chr(0) || kind || chr(0) || source_id) AS id,
       kind, 'synthetic' AS instance_id, source_id, project_id, thread_id, run_id, occurred_at,
       strftime(occurred + (revisions - 1) * INTERVAL 1 SECOND, '%Y-%m-%dT%H:%M:%S.000Z') AS source_updated_at,
       'partial' AS capture_quality, 't3_sqlite_v2' AS capture_source, 'v2' AS source_version,
       source_updated_at AS captured_at,
       sha256(original::VARCHAR || chr(0) || project_id || chr(0) || thread_id || chr(0) || run_id || chr(0) || occurred_at) AS payload_hash,
       json_merge_patch(metadata, json_object('content_redacted', retained)) AS data,
       model, IF(kind = 'thread', NULL, status) AS status, tool_name, tool_category, duration_ms,
       input_tokens, input_tokens // 3 AS cached_input_tokens, output_tokens, output_tokens // 3 AS reasoning_tokens,
       total_tokens, IF(kind = 'model_turn', 'complete', NULL) AS usage_status,
       length(retained) AS redacted_characters, length(data::VARCHAR) AS json_characters,
       3::INTEGER AS facts_version, lower(retained) AS search_text, 2::INTEGER AS search_version,
       NULL::BIGINT AS cache_write_tokens,
       IF(tool_category = 'shell', (status <> 'completed')::BIGINT, NULL) AS exit_code,
       IF(kind IN ('run', 'model_turn', 'thread'), provider, NULL) AS agent_provider,
       IF(kind = 'model_turn', model, NULL) AS resolved_model,
       IF(kind = 'model_turn', 'provider_turn', NULL) AS usage_scope,
       IF(kind = 'model_turn', 'provider_turn', NULL) AS usage_source,
       IF(kind = 'model_turn', turn_no = 2, NULL) AS has_subagents,
       duration_ms AS elapsed_ms,
       json_merge_patch(metadata, json_object('content_redacted', left(retained, 512),
                       'content_truncated', length(retained) > 512))::VARCHAR AS preview_doc
FROM docs
ORDER BY thread_no, turn_no, item, kind;
