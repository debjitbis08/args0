import type { AttachmentKind, MessageAttachment } from "../types";
import { scopeApiPath } from "./apiAuth";

export const MAX_IMAGE_ATTACHMENT_BYTES = 10 * 1024 * 1024; // 10 MiB
export const MAX_DOCUMENT_ATTACHMENT_BYTES = 20 * 1024 * 1024; // 20 MiB
export const MAX_ATTACHMENTS_PER_MESSAGE = 10;

const RASTER_IMAGE_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/jpg",
  "image/webp",
  "image/gif",
]);

export function classifyAttachmentKind(mediaType: string): AttachmentKind {
  const base = mediaType.split(";")[0]?.trim().toLowerCase() ?? "";
  return RASTER_IMAGE_MIMES.has(base) ? "image" : "document";
}

export function formatAttachmentBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

export function parseMessageAttachments(
  meta: Record<string, unknown> | undefined
): MessageAttachment[] {
  if (!meta || !Array.isArray(meta.attachments)) return [];
  const out: MessageAttachment[] = [];
  for (const raw of meta.attachments) {
    if (!raw || typeof raw !== "object") continue;
    const obj = raw as Record<string, unknown>;
    const blobHash =
      typeof obj.blob_hash === "string"
        ? obj.blob_hash
        : typeof obj.sha256 === "string"
          ? obj.sha256
          : "";
    const filename = typeof obj.filename === "string" ? obj.filename : "";
    if (!blobHash || !filename) continue;
    const mediaType =
      typeof obj.media_type === "string" && obj.media_type
        ? obj.media_type
        : "application/octet-stream";
    const kind: AttachmentKind =
      obj.kind === "image" || obj.kind === "document"
        ? obj.kind
        : classifyAttachmentKind(mediaType);
    const sizeBytes =
      typeof obj.size_bytes === "number" && Number.isFinite(obj.size_bytes)
        ? obj.size_bytes
        : 0;
    const id = typeof obj.id === "string" && obj.id ? obj.id : blobHash.slice(0, 12);
    out.push({
      id,
      blob_hash: blobHash,
      filename,
      media_type: mediaType,
      size_bytes: sizeBytes,
      kind,
    });
  }
  return out;
}

export function extractPastedImages(
  items: DataTransferItemList | null | undefined,
  now: Date = new Date()
): File[] {
  if (!items || items.length === 0) return [];
  const files: File[] = [];
  const stamp = [
    now.getFullYear(),
    String(now.getMonth() + 1).padStart(2, "0"),
    String(now.getDate()).padStart(2, "0"),
    "-",
    String(now.getHours()).padStart(2, "0"),
    String(now.getMinutes()).padStart(2, "0"),
    String(now.getSeconds()).padStart(2, "0"),
  ].join("");
  let idx = 0;
  for (let i = 0; i < items.length; i++) {
    const item = items[i];
    if (!item || item.kind !== "file") continue;
    const type = (item.type || "").toLowerCase();
    if (!type.startsWith("image/")) continue;
    const file = item.getAsFile();
    if (!file) continue;
    idx += 1;
    const ext =
      type === "image/jpeg" || type === "image/jpg"
        ? "jpg"
        : type === "image/webp"
          ? "webp"
          : type === "image/gif"
            ? "gif"
            : "png";
    const hasCustomName =
      file.name && file.name !== "image.png" && file.name !== "blob";
    const name = hasCustomName
      ? file.name
      : `pasted-image-${stamp}${idx > 1 ? `-${idx}` : ""}.${ext}`;
    files.push(
      hasCustomName ? file : new File([file], name, { type: file.type || "image/png" })
    );
  }
  return files;
}

export function buildAttachmentUrl(
  att: MessageAttachment,
  opts?: { download?: boolean }
): string {
  const params = new URLSearchParams();
  params.set("filename", att.filename);
  params.set("media_type", att.media_type);
  if (opts?.download) params.set("download", "true");
  const raw = `/api/attachments/${encodeURIComponent(att.blob_hash)}?${params.toString()}`;
  return scopeApiPath(raw);
}

export async function uploadAttachmentFile(
  file: File
): Promise<MessageAttachment> {
  const mediaType = file.type || "application/octet-stream";
  const kind = classifyAttachmentKind(mediaType);
  const maxBytes =
    kind === "image"
      ? MAX_IMAGE_ATTACHMENT_BYTES
      : MAX_DOCUMENT_ATTACHMENT_BYTES;
  if (file.size === 0) {
    throw new Error(`"${file.name}" is empty`);
  }
  if (file.size > maxBytes) {
    throw new Error(
      `"${file.name}" (${formatAttachmentBytes(file.size)}) exceeds the ${formatAttachmentBytes(maxBytes)} limit`
    );
  }
  const resp = await fetch("/api/attachments", {
    method: "POST",
    headers: {
      "Content-Type": mediaType,
      "X-Filename": encodeURIComponent(file.name || "attachment"),
    },
    body: file,
  });
  if (!resp.ok) {
    const text = (await resp.text()).trim();
    throw new Error(text || `Upload failed (HTTP ${resp.status})`);
  }
  return (await resp.json()) as MessageAttachment;
}

export async function downloadAttachment(att: MessageAttachment): Promise<void> {
  const raw = `/api/attachments/${encodeURIComponent(att.blob_hash)}?filename=${encodeURIComponent(att.filename)}&media_type=${encodeURIComponent(att.media_type)}&download=true`;
  const resp = await fetch(raw);
  if (!resp.ok) {
    throw new Error(`Download failed (HTTP ${resp.status})`);
  }
  const blob = await resp.blob();
  const objUrl = URL.createObjectURL(blob);
  try {
    const a = document.createElement("a");
    a.href = objUrl;
    a.download = att.filename;
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
  } finally {
    setTimeout(() => URL.revokeObjectURL(objUrl), 5000);
  }
}
