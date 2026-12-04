"""Append neutral terminal runs to a writable T3 projection while load is running."""

import json
import sqlite3

from common import iso, utcnow


SCHEMA = """
PRAGMA journal_mode=WAL;
CREATE TABLE projection_projects(project_id TEXT PRIMARY KEY, title TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT);
CREATE TABLE orchestration_v2_projection_threads(payload_json TEXT, updated_at TEXT, project_id TEXT);
CREATE TABLE orchestration_v2_projection_runs(payload_json TEXT, requested_at TEXT, completed_at TEXT, thread_id TEXT, ordinal INTEGER);
CREATE TABLE orchestration_v2_projection_messages(payload_json TEXT, updated_at TEXT, message_id TEXT PRIMARY KEY, thread_id TEXT, run_id TEXT, created_at TEXT);
CREATE INDEX runs_by_thread ON orchestration_v2_projection_runs(thread_id, ordinal);
CREATE INDEX messages_by_thread ON orchestration_v2_projection_messages(thread_id, created_at);
"""


def append(db, number):
    project = "live-project"
    thread = f"live-thread-{number}"
    run = f"live-run-{number}"
    at = iso(utcnow())
    model = {"provider": "codex", "model": "gpt-5.4"}
    with db:
        db.execute("INSERT OR IGNORE INTO projection_projects VALUES (?, ?, ?, ?, NULL)",
                   (project, "Synthetic live project", at, at))
        db.execute("INSERT INTO orchestration_v2_projection_threads VALUES (?, ?, ?)",
                   (json.dumps(dict(id=thread, projectId=project, title="Synthetic live thread",
                                    createdAt=at, updatedAt=at, modelSelection=model)), at, project))
        db.execute("INSERT INTO orchestration_v2_projection_runs VALUES (?, ?, ?, ?, 1)",
                   (json.dumps(dict(id=run, threadId=thread, status="completed", ordinal=1,
                                    requestedAt=at, completedAt=at, updatedAt=at,
                                    userMessageId=f"{thread}-user", modelSelection=model)), at, at, thread))
        for role in ("user", "assistant"):
            message = f"{thread}-{role}"
            db.execute("INSERT INTO orchestration_v2_projection_messages VALUES (?, ?, ?, ?, ?, ?)",
                       (json.dumps(dict(id=message, role=role, text="Synthetic live collection check.",
                                        threadId=thread, runId=run, createdAt=at, updatedAt=at)),
                        at, message, thread, run, at))
    return at


def create(path):
    with sqlite3.connect(path) as db:
        db.executescript(SCHEMA)
        append(db, 0)


def write(path, stop, events):
    with sqlite3.connect(path) as db:
        number = 1
        while not stop.is_set():
            events.append({"number": number, "committed_at": append(db, number)})
            number += 1
            stop.wait(2)
