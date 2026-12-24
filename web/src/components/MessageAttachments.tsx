import { For, Show, createEffect, createSignal, onCleanup } from "solid-js";
import { Portal } from "solid-js/web";
import type { MessageAttachment } from "../types";
import { getApiToken } from "../utils/apiAuth";
import {
  buildAttachmentUrl,
  downloadAttachment,
  formatAttachmentBytes,
} from "../utils/attachments";

function AttachmentImageThumb(props: {
  attachment: MessageAttachment;
  onOpen: (src: string, att: MessageAttachment) => void;
}) {
  const [src, setSrc] = createSignal<string | null>(null);
  const [failed, setFailed] = createSignal(false);

  createEffect(() => {
    const att = props.attachment;
    setFailed(false);
    let revoked = false;
    let objectUrl: string | null = null;

    if (!getApiToken()) {
      setSrc(buildAttachmentUrl(att));
      return;
    }

    const raw = `/api/attachments/${encodeURIComponent(att.blob_hash)}?filename=${encodeURIComponent(att.filename)}&media_type=${encodeURIComponent(att.media_type)}`;
    fetch(raw)
      .then((res) => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        return res.blob();
      })
      .then((blob) => {
        if (revoked) return;
        objectUrl = URL.createObjectURL(blob);
        setSrc(objectUrl);
      })
      .catch(() => {
        if (!revoked) setFailed(true);
      });

    onCleanup(() => {
      revoked = true;
      if (objectUrl) URL.revokeObjectURL(objectUrl);
    });
  });

  return (
    <button
      type="button"
      class="msg-att-img-btn"
      title={`${props.attachment.filename} (${formatAttachmentBytes(props.attachment.size_bytes)})`}
      onClick={() => {
        const s = src();
        if (s) props.onOpen(s, props.attachment);
      }}
    >
      <Show
        when={!failed() && src()}
        fallback={
          <span class="msg-att-img-fallback">
            {failed() ? "Unavailable" : "Loading..."}
          </span>
        }
      >
        {(url) => (
          <img
            src={url()}
            alt={props.attachment.filename}
            class="msg-att-img"
            loading="lazy"
          />
        )}
      </Show>
      <span class="msg-att-img-caption">{props.attachment.filename}</span>
    </button>
  );
}

export default function MessageAttachments(props: {
  attachments: MessageAttachment[];
}) {
  const [lightbox, setLightbox] = createSignal<{
    src: string;
    att: MessageAttachment;
  } | null>(null);

  const images = () => props.attachments.filter((a) => a.kind === "image");
  const docs = () => props.attachments.filter((a) => a.kind !== "image");

  createEffect(() => {
    if (!lightbox()) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setLightbox(null);
    };
    window.addEventListener("keydown", onKey);
    onCleanup(() => window.removeEventListener("keydown", onKey));
  });

  return (
    <Show when={props.attachments.length > 0}>
      <div class="msg-attachments">
        <Show when={images().length > 0}>
          <div class="msg-att-images">
            <For each={images()}>
              {(att) => (
                <AttachmentImageThumb
                  attachment={att}
                  onOpen={(src, a) => setLightbox({ src, att: a })}
                />
              )}
            </For>
          </div>
        </Show>

        <Show when={docs().length > 0}>
          <div class="msg-att-docs">
            <For each={docs()}>
              {(att) => (
                <button
                  type="button"
                  class="msg-att-doc-chip"
                  title={`Download ${att.filename} (${att.media_type})`}
                  onClick={() => void downloadAttachment(att)}
                >
                  <svg
                    width="13"
                    height="13"
                    viewBox="0 0 16 16"
                    fill="none"
                    stroke="currentColor"
                    stroke-width="1.5"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    aria-hidden="true"
                  >
                    <path d="M9.5 2H4a1 1 0 0 0-1 1v10a1 1 0 0 0 1 1h8a1 1 0 0 0 1-1V5.5L9.5 2z" />
                    <path d="M9.5 2v3.5H13" />
                  </svg>
                  <span class="msg-att-doc-name">{att.filename}</span>
                  <span class="msg-att-doc-size muted">
                    {formatAttachmentBytes(att.size_bytes)}
                  </span>
                </button>
              )}
            </For>
          </div>
        </Show>
      </div>

      <Show when={lightbox()}>
        {(lb) => (
          // Portal: message rows sit under transformed/virtualized ancestors that would trap `position: fixed`.
          <Portal>
          <div
            class="att-lightbox-backdrop"
            role="dialog"
            aria-modal="true"
            aria-label={lb().att.filename}
            onClick={() => setLightbox(null)}
          >
            <div
              class="att-lightbox-dialog"
              onClick={(e) => e.stopPropagation()}
            >
              <div class="att-lightbox-hdr">
                <span class="att-lightbox-title">
                  {lb().att.filename}{" "}
                  <span class="muted">
                    ({formatAttachmentBytes(lb().att.size_bytes)})
                  </span>
                </span>
                <div class="att-lightbox-actions">
                  <button
                    type="button"
                    class="compact-btn"
                    onClick={() => void downloadAttachment(lb().att)}
                  >
                    Download
                  </button>
                  <button
                    type="button"
                    class="compact-btn"
                    aria-label="Close image preview"
                    onClick={() => setLightbox(null)}
                  >
                    ✕
                  </button>
                </div>
              </div>
              <div class="att-lightbox-body">
                <img src={lb().src} alt={lb().att.filename} />
              </div>
            </div>
          </div>
          </Portal>
        )}
      </Show>
    </Show>
  );
}
