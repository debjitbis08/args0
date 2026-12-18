//! One local stdio server per semantic query. No shared document or session state.
use crate::repo_index::AnalysisPathPolicy;
use anyhow::{ensure, Context, Result};
use args0_core::config::LspServerConfig;
use percent_encoding::{percent_decode_str, utf8_percent_encode, CONTROLS};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

pub(super) struct Anchor<'a> {
    pub path: &'a str,
    pub text: &'a str,
    pub line: usize,
    pub character: usize,
}

fn file_uri(path: &Path) -> Result<String> {
    const ESCAPE: &percent_encoding::AsciiSet =
        &CONTROLS.add(b' ').add(b'#').add(b'?').add(b'%').add(b'\\');
    let escaped = utf8_percent_encode(path.to_str().context("non-UTF8 path")?, ESCAPE);
    Ok(format!("file://{escaped}"))
}

async fn location(
    root: &Path,
    policy: &AnalysisPathPolicy<'_>,
    item: &Value,
) -> Option<(String, u64)> {
    let (uri, range) = if let Some(uri) = item.get("targetUri") {
        (
            uri,
            item.get("targetSelectionRange")
                .unwrap_or(&item["targetRange"]),
        )
    } else {
        (&item["uri"], &item["range"])
    };
    let line = range["start"]["line"].as_u64()?.checked_add(1)?;
    let raw = uri.as_str()?.strip_prefix("file://")?;
    if !raw.starts_with('/') || raw.contains(['?', '#']) {
        return None;
    }
    let decoded = percent_decode_str(raw).decode_utf8().ok()?;
    let path = Path::new(decoded.as_ref());
    if !policy.allows(path.strip_prefix(root).ok()?.to_str()?) {
        return None;
    }
    let target = tokio::fs::canonicalize(path).await.ok()?;
    let rel = target.strip_prefix(root).ok()?.to_str()?;
    if !policy.allows(rel) || !tokio::fs::metadata(&target).await.ok()?.is_file() {
        return None;
    }
    Some((rel.to_owned(), line))
}

struct Client {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Client {
    async fn send(&mut self, message: Value) -> Result<()> {
        let body = serde_json::to_vec(&message)?;
        self.input
            .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await?;
        self.input.write_all(&body).await?;
        self.input.flush().await?;
        Ok(())
    }

    async fn receive(&mut self) -> Result<Value> {
        let mut headers = (&mut self.output).take(8192);
        let mut length = None;
        loop {
            let mut line = String::new();
            headers.read_line(&mut line).await?;
            ensure!(line.ends_with("\r\n"), "invalid LSP header");
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("Content-Length") {
                    ensure!(length.is_none(), "duplicate length");
                    length = Some(value.trim().parse::<usize>()?);
                }
            }
        }
        let size = length.context("missing length")?;
        ensure!(size <= 8 * 1024 * 1024, "oversized LSP message");
        let mut body = vec![0; size];
        self.output.read_exact(&mut body).await?;
        Ok(serde_json::from_slice(&body)?)
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let mut message = self.receive().await?;
            if message.get("method").is_some() || message["id"] != id {
                continue;
            }
            ensure!(message.get("error").is_none(), "LSP request failed");
            return Ok(message.get_mut("result").context("missing result")?.take());
        }
    }

    async fn session(
        &mut self,
        root: &Path,
        anchor: Anchor<'_>,
        definition: bool,
    ) -> Result<Value> {
        let uri = file_uri(&root.join(anchor.path))?;
        let language = match Path::new(anchor.path)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
        {
            "rs" => "rust",
            "ts" | "mts" | "cts" => "typescript",
            "tsx" => "typescriptreact",
            "js" | "mjs" | "cjs" => "javascript",
            "jsx" => "javascriptreact",
            "py" => "python",
            other => other,
        };
        self.request(
            1,
            "initialize",
            json!({"processId":null,"rootUri":file_uri(root)?,"capabilities":{}}),
        )
        .await?;
        self.send(json!({"jsonrpc":"2.0","method":"initialized","params":{}}))
            .await?;
        self.send(
            json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{
                "uri":uri,"languageId":language,"version":1,"text":anchor.text
            }}}),
        )
        .await?;
        let mut params = json!({"textDocument":{"uri":uri},"position":{"line":anchor.line-1,"character":anchor.character}});
        let method = if definition {
            "textDocument/definition"
        } else {
            params["context"] = json!({"includeDeclaration":false});
            "textDocument/references"
        };
        let result = self.request(2, method, params).await?;
        self.request(3, "shutdown", Value::Null).await?;
        self.send(json!({"jsonrpc":"2.0","method":"exit"})).await?;
        Ok(result)
    }
}

pub(super) async fn lookup(
    cfg: &LspServerConfig,
    root: &Path,
    policy: &AnalysisPathPolicy<'_>,
    anchor: Anchor<'_>,
    definition: bool,
) -> Result<BTreeSet<(String, u64)>> {
    let mut process: Option<Child> = None;
    let outcome = timeout(Duration::from_millis(cfg.timeout_ms), async {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .current_dir(root)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear();
        for key in [
            "PATH",
            "HOME",
            "USER",
            "LANG",
            "TMPDIR",
            "LC_ALL",
            "LC_CTYPE",
            "SystemRoot",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let child = process.insert(cmd.spawn()?);
        let mut client = Client {
            input: child.stdin.take().context("missing stdin")?,
            output: BufReader::new(child.stdout.take().context("missing stdout")?),
        };
        let result = client.session(root, anchor, definition).await?;
        drop(client);
        ensure!(child.wait().await?.success(), "LSP exited unsuccessfully");
        let items = match result {
            Value::Null => vec![],
            Value::Array(items) => items,
            Value::Object(_) => vec![result],
            _ => anyhow::bail!("invalid LSP result"),
        };
        let mut hits = BTreeSet::new();
        for item in items {
            if let Some(hit) = location(root, policy, &item).await {
                hits.insert(hit);
            }
        }
        Ok(hits)
    })
    .await;
    if !matches!(outcome, Ok(Ok(_))) {
        if let Some(mut child) = process {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // SAFETY: the unreaped child leads the private group created above.
                unsafe {
                    libc::killpg(pid as libc::pid_t, libc::SIGKILL);
                }
            }
            let _ = child.kill().await;
        }
    }
    outcome?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lsp_client_decodes_local_paths_and_rejects_authorities() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let path = root.join(format!("{} #%.rs", uuid::Uuid::new_v4()));
        std::fs::write(&path, "").unwrap();
        let cfg = Default::default();
        let policy = AnalysisPathPolicy::new(&[], &cfg);
        let mut item = json!({"uri":file_uri(&path).unwrap(),"range":{"start":{"line":3}}});
        assert_eq!(
            location(&root, &policy, &item).await,
            Some((path.file_name().unwrap().to_str().unwrap().into(), 4))
        );
        item["uri"] = json!(format!("file://host{}", path.display()));
        assert!(location(&root, &policy, &item).await.is_none());
        std::fs::remove_file(path).unwrap();
    }
}
