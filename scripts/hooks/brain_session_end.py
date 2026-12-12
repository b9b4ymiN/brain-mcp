#!/usr/bin/env python3
"""Claude Code SessionEnd hook -> brain-mcp Inbox (v2 P1.6).

Reads the hook JSON from stdin, builds a short summary from the session
transcript (first user prompt + last assistant reply) and sends it with
`brain_propose {kind: "session_summary"}`. The server redacts secrets,
applies the per-token daily cap and puts the summary in the Inbox; nothing
is written to the brain until someone approves it.

Environment (never put the token in a file in the repo):
  BRAIN_MCP_URL    e.g. https://brain.example.com/mcp
  BRAIN_MCP_TOKEN  a token with the `propose` scope
  BRAIN_MCP_SPACE  optional space name (default: the token's default space)

Standard library only. Always exits 0 so a brain outage never blocks the
client; problems go to stderr.
"""
import json
import os
import sys
import urllib.request

MAX_CHARS = 1500


def _text(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return "\n".join(
            b.get("text", "") for b in content if isinstance(b, dict) and b.get("type") == "text"
        )
    return ""


def summarize(transcript_path):
    first_user, last_assistant = "", ""
    with open(transcript_path, encoding="utf-8") as fh:
        for line in fh:
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            msg = ev.get("message") or {}
            role = msg.get("role") or ev.get("type")
            text = _text(msg.get("content")).strip()
            if not text:
                continue
            if role == "user" and not first_user:
                first_user = text
            elif role == "assistant":
                last_assistant = text
    if not first_user and not last_assistant:
        return ""
    half = MAX_CHARS // 2
    return f"Asked: {first_user[:half]}\n\nOutcome: {last_assistant[-half:]}"


def _post(url, token, payload, session=None):
    headers = {
        "Content-Type": "application/json",
        "Accept": "application/json, text/event-stream",
        "Authorization": f"Bearer {token}",
    }
    if session:
        headers["Mcp-Session-Id"] = session
    req = urllib.request.Request(url, json.dumps(payload).encode(), headers)
    with urllib.request.urlopen(req, timeout=20) as resp:
        body = resp.read().decode("utf-8", "replace")
        sid = resp.headers.get("Mcp-Session-Id") or session
    if not body.strip():
        return None, sid
    if body.lstrip().startswith("{"):
        return json.loads(body), sid
    data = None
    for line in body.splitlines():  # SSE: take the last data: line
        if line.startswith("data:") and line[5:].strip():
            data = json.loads(line[5:])
    return data, sid


def send(url, token, summary, session_id, space=None):
    init = {
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "brain-session-end-hook", "version": "1"}},
    }
    _, sid = _post(url, token, init)
    _post(url, token, {"jsonrpc": "2.0", "method": "notifications/initialized"}, sid)
    args = {"kind": "session_summary", "summary": summary, "session_id": session_id}
    if space:
        args["space"] = space
    call = {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "brain_propose", "arguments": args}}
    res, _ = _post(url, token, call, sid)
    return res


def main():
    url, token = os.environ.get("BRAIN_MCP_URL"), os.environ.get("BRAIN_MCP_TOKEN")
    if not url or not token:
        print("brain hook: BRAIN_MCP_URL / BRAIN_MCP_TOKEN not set, skipping", file=sys.stderr)
        return
    try:
        hook = json.load(sys.stdin)
        summary = summarize(hook["transcript_path"])
        if not summary:
            return
        res = send(url, token, summary, hook.get("session_id", ""), os.environ.get("BRAIN_MCP_SPACE"))
        result = (res or {}).get("result") or {}
        text = _text(result.get("content"))
        print(f"brain hook: {text[:300] or res}", file=sys.stderr)
    except Exception as exc:  # never block the client
        print(f"brain hook: {exc}", file=sys.stderr)


if __name__ == "__main__":
    main()
