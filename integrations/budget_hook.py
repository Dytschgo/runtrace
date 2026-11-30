"""UserPromptSubmit hook for Claude Code and Codex. Uses only the loopback API."""

import argparse
import http.client
import json
import sys
import uuid


def check(args, payload):
    session = payload.get("session_id")
    if not isinstance(session, str) or not session or len(session) > 256:
        raise ValueError("No session ID")
    estimate = {key: amount for key, amount in (
        ("tokens", args.tokens), ("usd", args.usd), ("quota_pct", args.quota_pct)
    ) if amount is not None}
    request = {"agent": args.agent, "provider": args.provider,
               "session_id": session, "estimate": estimate}
    connection = http.client.HTTPConnection("127.0.0.1", args.port, timeout=1.5)
    try:
        connection.request("POST", "/api/v1/budget/can-i-spend", json.dumps(request),
                           {"Content-Type": "application/json"})
        with connection.getresponse() as reply:
            if reply.status != 200:
                raise ValueError(f"Budget check returned HTTP {reply.status}")
            return json.loads(reply.read(256 * 1024))
    finally:
        connection.close()


def run(args, read, decide=check):
    try:
        payload = json.load(read)
        result = decide(args, payload)
        if result["allowed"] is False:
            reason = result["reason"]
            return {"decision": "block", "reason": f"Runtrace denied this turn. {reason}"}
        if result["allowed"] is not True:
            raise ValueError("Missing budget decision")
        reservation = str(uuid.UUID(result["reservation_id"]))
        expiry = result["expires_at"]
        if not isinstance(expiry, str) or not expiry:
            raise ValueError("Missing expiry")
        return {"hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": (
                f"Runtrace reserved this turn's configured estimate through {expiry}. "
                f"Reservation ID {reservation}. Settle it with report_spend when actual "
                "usage is known. Check separately before more work than the estimate covers."
            ),
        }}
    except (OSError, ValueError, TypeError, KeyError, AttributeError, http.client.HTTPException):
        return {"systemMessage": "Runtrace budget check unavailable. This turn is continuing without a reservation."}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agent", required=True, choices=("claude", "codex"))
    parser.add_argument("--provider", required=True)
    parser.add_argument("--port", type=int, default=4310, choices=range(1, 65536), metavar="PORT")
    parser.add_argument("--tokens", type=int)
    parser.add_argument("--usd", type=float)
    parser.add_argument("--quota-pct", type=float)
    args = parser.parse_args()
    print(json.dumps(run(args, sys.stdin)))


if __name__ == "__main__":
    main()
