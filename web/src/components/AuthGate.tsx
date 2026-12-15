import { createSignal, Show } from "solid-js";
import BrandLogo from "./BrandLogo";
import {
  exchangePairingCode,
  setApiToken,
  takePendingPairCode,
} from "../utils/apiAuth";

function defaultDeviceName(): string {
  const ua = typeof navigator !== "undefined" ? navigator.userAgent : "";
  if (/iPhone/i.test(ua)) return "iPhone";
  if (/iPad/i.test(ua)) return "iPad";
  if (/Android/i.test(ua)) return "Android device";
  if (/Mac OS X/i.test(ua)) return "Mac";
  if (/Windows/i.test(ua)) return "Windows PC";
  if (/Linux/i.test(ua)) return "Linux device";
  return "Browser";
}

/**
 * Full-screen unlock screen shown when the daemon requires auth and this browser has no
 * valid credential: pair with a one-time code (`args0 pair` / Settings) or paste a token.
 */
export default function AuthGate(props: { onUnlocked: () => void; reason?: string }) {
  const pending = takePendingPairCode();
  const [mode, setMode] = createSignal<"pair" | "token">("pair");
  const [code, setCode] = createSignal(pending ?? "");
  const [name, setName] = createSignal(defaultDeviceName());
  const [token, setToken] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [err, setErr] = createSignal<string | null>(null);

  const submit = async (e: Event) => {
    e.preventDefault();
    setErr(null);
    setBusy(true);
    try {
      if (mode() === "pair") {
        if (!code().trim()) throw new Error("Enter the pairing code.");
        await exchangePairingCode(code().trim(), name().trim());
      } else {
        if (!token().trim()) throw new Error("Paste an access token.");
        setApiToken(token().trim());
        const resp = await fetch("/api/auth/status");
        const status = resp.ok ? await resp.json() : null;
        if (!status?.authenticated) {
          setApiToken(null);
          throw new Error("That token was not accepted.");
        }
      }
      props.onUnlocked();
    } catch (error) {
      setErr(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div class="profile-gate-backdrop">
      <form class="card profile-gate-modal auth-gate" onSubmit={submit}>
        <div class="profile-gate-hdr">
          <BrandLogo size="lg" />
          <div>
            <h1>Unlock this workbench</h1>
            <p class="muted">
              {props.reason ??
                "This args0 daemon requires authentication for remote access."}
            </p>
          </div>
        </div>

        <div class="auth-gate-tabs" role="tablist">
          <button
            type="button"
            role="tab"
            aria-selected={mode() === "pair"}
            class={`chip-btn ${mode() === "pair" ? "active-chip" : ""}`}
            onClick={() => setMode("pair")}
          >
            Pair with code
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={mode() === "token"}
            class={`chip-btn ${mode() === "token" ? "active-chip" : ""}`}
            onClick={() => setMode("token")}
          >
            Paste token
          </button>
        </div>

        <Show
          when={mode() === "pair"}
          fallback={
            <label class="field full-width">
              Access token
              <input
                type="password"
                autocomplete="off"
                value={token()}
                onInput={(e) => setToken(e.currentTarget.value)}
              />
              <span class="field-hint">
                The admin token from <code>~/.local/share/args0/api.token</code>.
              </span>
            </label>
          }
        >
          <label class="field full-width">
            Pairing code
            <input
              class="mono"
              autocomplete="one-time-code"
              autocapitalize="characters"
              spellcheck={false}
              placeholder="XXXX-XXXX-XXXX-XXXX-XXXXX-XXXXX"
              value={code()}
              onInput={(e) => setCode(e.currentTarget.value)}
            />
            <span class="field-hint">
              Run <code>args0 pair</code> on the host, or use Settings → Remote Access on a
              paired device. Codes expire after 5 minutes and work once.
            </span>
          </label>
          <label class="field full-width">
            Device name
            <input
              maxlength={64}
              value={name()}
              onInput={(e) => setName(e.currentTarget.value)}
            />
          </label>
        </Show>

        <Show when={err()}>
          <p class="danger-text">{err()}</p>
        </Show>

        <div class="profile-gate-actions">
          <span class="muted mono-small">Credentials stay in this browser only.</span>
          <button type="submit" class="primary" disabled={busy()}>
            {busy() ? "Unlocking..." : mode() === "pair" ? "Pair device" : "Unlock"}
          </button>
        </div>
      </form>
    </div>
  );
}
