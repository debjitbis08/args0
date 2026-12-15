import { createSignal, For, onMount, Show } from "solid-js";

interface DeviceView {
  id: string;
  name: string;
  created_at: number;
  last_used_at: number | null;
}

interface PairingCode {
  code: string;
  expires_at: number;
  ttl_secs: number;
}

const fmtTime = (secs: number | null) =>
  secs ? new Date(secs * 1000).toLocaleString() : "never";

/** Settings section: mint pairing codes and list/revoke paired devices. */
export default function RemoteAccess() {
  const [devices, setDevices] = createSignal<DeviceView[]>([]);
  const [pairing, setPairing] = createSignal<PairingCode | null>(null);
  const [err, setErr] = createSignal<string | null>(null);
  const [copied, setCopied] = createSignal(false);

  const call = async (input: string, init?: RequestInit) => {
    const resp = await fetch(input, init);
    if (resp.status === 401) {
      throw new Error("Managing devices requires the admin token or a paired device.");
    }
    if (!resp.ok) throw new Error((await resp.text()) || `HTTP ${resp.status}`);
    return resp;
  };

  const refresh = async () => {
    setErr(null);
    try {
      setDevices((await (await call("/api/devices")).json()) as DeviceView[]);
    } catch (error) {
      setErr(error instanceof Error ? error.message : String(error));
    }
  };

  const startPairing = async () => {
    setErr(null);
    setCopied(false);
    try {
      const resp = await call("/api/pair/start", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: "{}",
      });
      setPairing((await resp.json()) as PairingCode);
    } catch (error) {
      setErr(error instanceof Error ? error.message : String(error));
    }
  };

  const copyCode = async () => {
    const p = pairing();
    if (!p) return;
    try {
      await navigator.clipboard.writeText(p.code);
      setCopied(true);
    } catch {
      setCopied(false);
    }
  };

  const revoke = async (d: DeviceView) => {
    if (!window.confirm(`Revoke "${d.name}"? Its open sessions close immediately.`)) return;
    try {
      await call(`/api/devices/${encodeURIComponent(d.id)}`, { method: "DELETE" });
      await refresh();
    } catch (error) {
      setErr(error instanceof Error ? error.message : String(error));
    }
  };

  onMount(() => void refresh());

  return (
    <section class="settings-section">
      <div class="settings-section-hdr">
        <div>
          <h2>Remote Access &amp; Paired Devices</h2>
          <p class="muted">
            Pair phones, tablets or other machines (e.g. over Tailscale) with a one-time code.
            Each device gets its own revocable token.
          </p>
        </div>
      </div>

      <div class="card opt-section">
        <div class="opt-section-hdr">
          <h3>Pair New Device</h3>
          <button type="button" class="primary" onClick={() => void startPairing()}>
            Generate code
          </button>
        </div>
        <Show when={pairing()}>
          {(p) => (
            <div class="remote-pair-code">
              <code class="mono">{p().code}</code>
              <button type="button" class="compact-btn" onClick={() => void copyCode()}>
                {copied() ? "Copied" : "Copy"}
              </button>
              <span class="muted mono-small">
                Single use · expires {new Date(p().expires_at * 1000).toLocaleTimeString()}
              </span>
            </div>
          )}
        </Show>
      </div>

      <div class="card opt-section">
        <div class="opt-section-hdr">
          <h3>Paired Devices</h3>
          <button type="button" class="compact-btn" onClick={() => void refresh()}>
            Refresh
          </button>
        </div>
        <Show when={err()}>
          <p class="danger-text">{err()}</p>
        </Show>
        <Show when={devices().length > 0} fallback={<p class="muted">No paired devices.</p>}>
          <ul class="remote-device-list">
            <For each={devices()}>
              {(d) => (
                <li>
                  <div>
                    <strong>{d.name}</strong>
                    <div class="muted mono-small">
                      {d.id} · paired {fmtTime(d.created_at)} · last used {fmtTime(d.last_used_at)}
                    </div>
                  </div>
                  <button type="button" class="danger-btn" onClick={() => void revoke(d)}>
                    Revoke
                  </button>
                </li>
              )}
            </For>
          </ul>
        </Show>
      </div>
    </section>
  );
}
