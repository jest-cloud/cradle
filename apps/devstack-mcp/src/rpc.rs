//! Both stdio dialects use the checked-in contract; malformed requests never
//! reach the service. Client-supplied metadata does not affect authorization.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::sync::LazyLock;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
static TOOLS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("../../../contract/tools.json")).unwrap());
const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const GUIDE: &str = "Manage local development environments for Git worktrees, from the Compose file of any project. Call stack_inspect first with the absolute path of the checkout you are working in. For a read-only sharing review, inspect, plan only if approved, report placement and stop without changes. Never reset shared data. Offer a private service instead. For an explicit Add project request, call stack_add with scope project and the selected worktree, even if already registered. Cradle configures the main worktree and matching worktrees. Check provider isolation and never grant shared credentials. Inspect the returned worktree. Stop after registration unless the user also requested execution. For ordinary worktree setup use stack_add without scope on UNREGISTERED or changed policy. Never widen scope on a refusal. For execution call stack_plan with the returned worktree. Start an unblocked plan with a fresh request_id. Poll stack_status with job_id until done. If a status warning says the app runs an older build, plan and start again to rebuild it. Run the listed checks via stack_check and poll each job. Handoff only a verified HTTPS URL for requested review. Finally release your own lease. Use stack_remove only for explicitly requested whole-project removal, with preview first. Use stack_retire only for explicitly requested cleanup of a merged worktree. Never expose handles, bypass TLS, or start services with shell commands.";
fn identifier(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 96
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    })
}
pub fn valid(name: &str, a: &Value) -> bool {
    let Some(t) = TOOLS["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
    else {
        return false;
    };
    let spec = &t["inputSchema"];
    let Some(obj) = a.as_object() else {
        return false;
    };
    if !spec["required"]
        .as_array()
        .unwrap()
        .iter()
        .all(|k| obj.contains_key(k.as_str().unwrap()))
    {
        return false;
    }
    obj.iter().all(|(k, v)| {
        !spec["properties"][k].is_null()
            && match k.as_str() {
                "worktree" => v.as_str().is_some_and(|s| {
                    s.starts_with('/') && s.len() <= 4096 && !s.contains(['\0', '\n', '\r'])
                }),
                "scope" if name == "stack_add" => {
                    matches!(v.as_str(), Some("project" | "worktree"))
                }
                "scope" => matches!(v.as_str(), Some("project" | "worktree" | "machine")),
                "placement" => matches!(
                    v.as_str(),
                    Some(
                        "inherit"
                            | "configured"
                            | "private"
                            | "create_shared"
                            | "promote"
                            | "always"
                            | "auto"
                            | "offer"
                            | "withdraw"
                            | "connect"
                            | "add_private"
                            | "add_project"
                            | "remove"
                    )
                ),
                "image" => v.as_str().is_some_and(|s| {
                    !s.is_empty()
                        && s.len() <= 512
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_/:.@".contains(&b))
                }),
                "action" if name == "stack_remove" => {
                    matches!(v.as_str(), Some("preview" | "remove"))
                }
                "action" => matches!(v.as_str(), Some("preview" | "save")),
                "into" => v.as_str().is_some_and(|s| {
                    s.len() <= 255
                        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
                }),
                "lines" => v.as_u64().is_some_and(|n| (1..=200).contains(&n)),
                "private_services" => v.as_array().is_some_and(|items| {
                    items.len() <= 128
                        && items
                            .iter()
                            .enumerate()
                            .all(|(index, item)| identifier(item) && !items[..index].contains(item))
                }),
                _ => identifier(v),
            }
    })
}
pub async fn line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut buffer = Vec::new();
    if reader
        .take(1_048_577)
        .read_until(b'\n', &mut buffer)
        .await?
        == 0
    {
        return Ok(None);
    }
    ensure!(buffer.len() <= 1_048_576, "Request too large");
    Ok(Some(buffer))
}
fn err(code: i64, msg: &str) -> Value {
    json!({"code":code,"message":msg})
}
pub fn failure(code: &str, message: &str, action: &str) -> Value {
    json!({"ok":false,"error":{"code":code,"message":message,"retryable":matches!(code,"NOT_READY"|"STALE_PLAN"|"CAPACITY"|"ENGINE_DOWN"),"next_action":action}})
}
async fn dispatch(
    initialized: &mut bool,
    req: &Value,
    grant: &str,
    state: &std::path::Path,
) -> std::result::Result<Value, Value> {
    let method = req["method"]
        .as_str()
        .ok_or_else(|| err(-32600, "Invalid request"))?;
    let params = &req["params"];
    let version = params["_meta"]["io.modelcontextprotocol/protocolVersion"].as_str();
    let mut info = json!({"serverInfo":{"name":"devstack","version":env!("CARGO_PKG_VERSION")},"capabilities":{"tools":{"listChanged":false}},"instructions":GUIDE});
    if req["jsonrpc"] != "2.0" {
        return Err(err(-32600, "Invalid request"));
    }
    if method == "ping" {
        return Ok(json!({}));
    }
    let supported = [MODERN, LEGACY[0], LEGACY[1], LEGACY[2], LEGACY[3]];
    if let Some(v) = version
        && v != MODERN
    {
        return Err(
            json!({"code":-32022,"message":"Unsupported protocol version","data":{"supported":supported,"requested":v}}),
        );
    }
    if method == "server/discover" {
        info["supportedVersions"] = json!(supported);
        info["resultType"] = json!("complete");
        info["ttlMs"] = json!(0);
        info["cacheScope"] = json!("private");
        info["_meta"] = json!({"io.modelcontextprotocol/serverInfo":info["serverInfo"]});
        return Ok(info);
    }
    if method == "initialize" {
        let v = params["protocolVersion"]
            .as_str()
            .ok_or_else(|| err(-32602, "Missing protocolVersion"))?;
        info["protocolVersion"] = json!(if LEGACY.contains(&v) { v } else { LEGACY[0] });
        *initialized = true;
        return Ok(info);
    }
    if !*initialized && version != Some(MODERN) {
        return Err(err(-32600, "Initialize this MCP connection first"));
    }
    match method {
        "tools/list" => Ok(TOOLS.clone()),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = &params["arguments"];
            if !valid(name, args) {
                return Err(err(-32602, "Unknown tool or invalid arguments"));
            }
            let body = crate::request(state, grant, name, args.clone())
                .await
                .unwrap_or_else(|_| {
                    failure(
                        "ENGINE_DOWN",
                        "The local Cradle manager is unavailable.",
                        "Open Cradle and check Projects.",
                    )
                });
            Ok(
                json!({"isError":body["ok"]!=true,"structuredContent":body,"content":[{"type":"text","text":body.to_string()}]}),
            )
        }
        _ => Err(err(-32601, "Method not found")),
    }
}
pub async fn serve(state: &std::path::Path, grant: &str) -> Result<()> {
    let mut input = tokio::io::BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut initialized = false;
    while let Some(buf) = line(&mut input).await? {
        let parsed = serde_json::from_slice::<Value>(&buf);
        let mut envelope = json!({"jsonrpc":"2.0","id":null});
        match parsed {
            Err(_) => envelope["error"] = err(-32700, "Invalid JSON"),
            Ok(r) if !r.is_object() => envelope["error"] = err(-32600, "Invalid request"),
            Ok(r) => {
                if r.get("id").is_none() {
                    continue;
                }
                if !(r["id"].is_string() || r["id"].is_number()) {
                    envelope["error"] = err(-32600, "Invalid request identifier");
                } else {
                    envelope["id"] = r["id"].clone();
                    match dispatch(&mut initialized, &r, grant, state).await {
                        Ok(mut v) => {
                            if r["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"]
                                == MODERN
                                && matches!(r["method"].as_str(), Some("tools/list" | "tools/call"))
                            {
                                v["resultType"] = json!("complete");
                            }
                            envelope["result"] = v;
                        }
                        Err(e) => envelope["error"] = e,
                    }
                }
            }
        }
        output.write_all(format!("{envelope}\n").as_bytes()).await?;
        output.flush().await?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn discovery_and_legacy_handshake_are_independent() {
        let state = tempfile::tempdir().unwrap();
        let mut initialized = false;
        let mut req = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
        assert!(
            dispatch(&mut initialized, &req, "", state.path())
                .await
                .is_err()
        );
        req["params"]["_meta"] = json!({"io.modelcontextprotocol/protocolVersion":MODERN});
        req["method"] = json!("server/discover");
        let info = dispatch(&mut initialized, &req, "", state.path())
            .await
            .unwrap();
        assert_eq!(info["supportedVersions"][0], MODERN);
        assert_eq!(info["resultType"], "complete");
        req["method"] = json!("tools/list");
        assert_eq!(
            dispatch(&mut initialized, &req, "", state.path())
                .await
                .unwrap()["tools"]
                .as_array()
                .unwrap()
                .len(),
            13
        );
        assert!(!initialized);
        req["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("unsupported");
        assert_eq!(
            dispatch(&mut initialized, &req, "", state.path())
                .await
                .unwrap_err()["code"],
            -32022
        );
        req["method"] = json!("initialize");
        req["params"] = json!({"protocolVersion":LEGACY[0]});
        assert_eq!(
            dispatch(&mut initialized, &req, "", state.path())
                .await
                .unwrap()["protocolVersion"],
            LEGACY[0]
        );
        assert!(initialized);
    }
    #[test]
    fn enforce_contract() {
        for row in serde_json::from_str::<Value>(include_str!("../../../contract/walkthrough.json"))
            .unwrap()
            .as_array()
            .unwrap()
        {
            let call = &row["call"];
            assert!(valid(call["name"].as_str().unwrap(), &call["arguments"]));
        }
        assert!(!valid(
            "stack_logs",
            &json!({"worktree":"/tmp","service":"app.home","lines":201})
        ));
        assert!(!valid(
            "stack_start",
            &json!({"worktree":"/tmp","plan_id":"id","request_id":"key","cmd":"echo 1"})
        ));
        assert!(!valid("stack_inspect", &json!({"worktree":"relative"})));
        assert!(valid("stack_add", &json!({"worktree":"/app"})));
        assert!(valid(
            "stack_add",
            &json!({"worktree":"/app","scope":"project"})
        ));
        assert!(!valid(
            "stack_add",
            &json!({"worktree":"/app","scope":"machine"})
        ));
        assert!(!valid("stack_add", &json!({"worktree":"/app","app":"web"})));
        assert!(!valid(
            "stack_plan",
            &json!({"worktree":"/app","private_services":["a","a"]})
        ));
    }
}
