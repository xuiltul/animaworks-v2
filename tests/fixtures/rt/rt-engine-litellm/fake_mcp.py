import json
import sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    req_id = req.get("id")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "aw", "version": "test"},
        }}
    elif method == "tools/list":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"tools": [
            {"name": "send_message", "description": "Send a message",
             "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
            {"name": "read_memory_file", "description": "Read memory",
             "inputSchema": {"type": "object", "properties": {}}},
        ]}}
    elif method == "tools/call":
        params = req.get("params", {})
        args = params.get("arguments", {})
        if args.get("text"):
            resp = {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [{"type": "text", "text": "sent: " + json.dumps(args, ensure_ascii=False)}],
                "isError": False,
            }}
        else:
            resp = {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [{"type": "text", "text": "{\"error\": \"text required\"}"}],
                "isError": True,
            }}
    elif method == "notifications/initialized":
        continue
    else:
        if req_id is None:
            continue
        resp = {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "Method not found"}}
    print(json.dumps(resp), flush=True)
