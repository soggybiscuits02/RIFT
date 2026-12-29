"""@tool -> MCP: any `pub fn` marked @tool is exported as an MCP tool
with a JSON Schema derived from its static signature. Stdio transport,
JSON-RPC 2.0 (initialize / tools/list / tools/call / ping).
"""
from __future__ import annotations

import json
import sys

from .runtime import RiftTrap, fmt_value, jsonable
from .types import base_of

_PRIM_SCHEMA = {
    "bool": {"type": "boolean"},
    "str": {"type": "string"},
    "bytes": {"type": "string"},
    "float": {"type": "number"},
    "any": {},
    "void": {"type": "null"},
}


def ty_to_schema(ty, prog):
    if ty is None:
        return {}
    k = ty[0]
    if k == "int":
        s = {"type": "integer"}
        lo, hi = None, None
        return s
    if k == "refined":
        base = base_of(ty)
        s = ty_to_schema(base, prog)
        if base[0] == "int":
            s = dict(s)
            if ty[2][0] > -10**29:
                s["minimum"] = ty[2][0]
            s["maximum"] = ty[2][1]
        return s
    if k == "float":
        return {"type": "number"}
    if k in _PRIM_SCHEMA:
        return dict(_PRIM_SCHEMA[k])
    if k == "list":
        return {"type": "array", "items": ty_to_schema(ty[1], prog)}
    if k == "vec":
        return {"type": "array", "items": ty_to_schema(ty[1], prog)}
    if k == "opt":
        return {"anyOf": [ty_to_schema(ty[1], prog), {"type": "null"}]}
    if k == "enum":
        return {"type": "string", "enum": list(ty[2])}
    if k == "struct":
        fields = {}
        required = []
        for fname, fty in prog.struct_fields.get(ty[1], []):
            fields[fname] = ty_to_schema(fty, prog)
            required.append(fname)
        return {"type": "object", "properties": fields, "required": required,
                "additionalProperties": False}
    return {}


def build_tools(prog):
    tools = []
    for qname, sig in sorted(prog.fns.items()):
        decl = sig.decl
        if decl is None or not decl.pub:
            continue
        if not any(a.name == "tool" for a in decl.attrs):
            continue
        props = {}
        required = []
        for (pname, pty, _own, _sec) in sig.params:
            props[pname] = ty_to_schema(pty, prog)
            required.append(pname)
        tools.append({
            "name": decl.name,
            "description": (f"RIFT tool {qname} effects="
                            f"{','.join(sorted(sig.effects)) or 'pure'}"),
            "inputSchema": {"type": "object", "properties": props,
                            "required": required, "additionalProperties": False},
            "_symbol": qname,
        })
    return tools


def public_tools(tools):
    return [{k: v for k, v in t.items() if not k.startswith("_")} for t in tools]


def serve_stdio(prog, call_fn, instream=None, outstream=None, tools=None,
                call_tool=None, server_name="rift-mcp"):
    """call_fn(symbol, args_list) -> python value (raises RiftTrap).
    When call_tool(name, arguments) is given it handles tools/call
    directly (used by rift dev-mcp); tools defaults to @tool fns."""
    instream = instream or sys.stdin
    outstream = outstream or sys.stdout
    if tools is None:
        tools = build_tools(prog)
    by_name = {t["name"]: t for t in tools}

    def send(obj):
        outstream.write(json.dumps(obj, separators=(",", ":")) + "\n")
        outstream.flush()

    for line in instream:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception:
            continue
        method = req.get("method", "")
        rid = req.get("id")
        params = req.get("params") or {}
        if method == "initialize":
            send({"jsonrpc": "2.0", "id": rid, "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": server_name, "version": "0.3.0"}}})
        elif method == "ping":
            send({"jsonrpc": "2.0", "id": rid, "result": {}})
        elif method == "tools/list":
            send({"jsonrpc": "2.0", "id": rid,
                  "result": {"tools": public_tools(tools)}})
        elif method == "tools/call":
            name = params.get("name", "")
            arguments = params.get("arguments") or {}
            if call_tool is not None:
                try:
                    result = call_tool(name, arguments)
                except Exception as e:  # keep the server alive for the agent loop
                    send({"jsonrpc": "2.0", "id": rid, "result": {
                        "isError": True,
                        "content": [{"type": "text", "text": f"internal: {e}"}]}})
                    continue
                if isinstance(result, str):
                    send({"jsonrpc": "2.0", "id": rid, "result": {
                        "content": [{"type": "text", "text": result}],
                        "structuredContent": {"text": result},
                        "isError": False}})
                else:
                    send({"jsonrpc": "2.0", "id": rid, "result": {
                        "content": [{"type": "text", "text": json.dumps(result, separators=(",", ":"), ensure_ascii=False)}],
                        "structuredContent": result,
                        "isError": False}})
                continue
            tool = by_name.get(name)
            if tool is None:
                send({"jsonrpc": "2.0", "id": rid, "result": {
                    "isError": True,
                    "content": [{"type": "text",
                                 "text": f"unknown tool '{name}'"}]}})
                continue
            order = list(tool["inputSchema"]["properties"].keys())
            args = []
            for pname in order:
                v = arguments.get(pname)
                # JSON object -> RIFT struct dict
                if isinstance(v, dict) and "__type__" not in v:
                    props = tool["inputSchema"]["properties"].get(pname, {})
                    if props.get("type") == "object":
                        v = dict(v)
                args.append(v)
            try:
                result = call_fn(tool["_symbol"], args)
                send({"jsonrpc": "2.0", "id": rid, "result": {
                    "content": [{"type": "text", "text": fmt_value(result)}],
                    "structuredContent": jsonable(result),
                    "isError": False}})
            except RiftTrap as t:
                send({"jsonrpc": "2.0", "id": rid, "result": {
                    "isError": True,
                    "content": [{"type": "text",
                                 "text": f"{t.code}: {t.msg}"}]}})
            except Exception as e:  # keep the server alive for the agent loop
                send({"jsonrpc": "2.0", "id": rid, "result": {
                    "isError": True,
                    "content": [{"type": "text", "text": f"internal: {e}"}]}})
        elif rid is None:
            continue  # notification
        else:
            send({"jsonrpc": "2.0", "id": rid,
                  "error": {"code": -32601, "message": f"method not found: {method}"}})
    return 0
