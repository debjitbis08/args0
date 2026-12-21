import assert from "node:assert/strict";
import test from "node:test";
import {
  classifyAttachmentKind,
  formatAttachmentBytes,
  parseMessageAttachments,
} from "../src/utils/attachments.ts";

test("classifyAttachmentKind separates safe raster images from documents", () => {
  assert.equal(classifyAttachmentKind("image/png"), "image");
  assert.equal(classifyAttachmentKind("IMAGE/JPEG; charset=binary"), "image");
  assert.equal(classifyAttachmentKind("image/webp"), "image");
  assert.equal(classifyAttachmentKind("image/svg+xml"), "document");
  assert.equal(classifyAttachmentKind("application/pdf"), "document");
  assert.equal(classifyAttachmentKind("text/plain"), "document");
});

test("formatAttachmentBytes renders readable byte sizes", () => {
  assert.equal(formatAttachmentBytes(512), "512 B");
  assert.equal(formatAttachmentBytes(2048), "2.0 KiB");
  assert.equal(formatAttachmentBytes(3 * 1024 * 1024), "3.0 MiB");
});

test("parseMessageAttachments extracts valid attachment entries from message meta", () => {
  const hash = "a".repeat(64);
  const parsed = parseMessageAttachments({
    attachments: [
      {
        id: "att1",
        blob_hash: hash,
        filename: "screenshot.png",
        media_type: "image/png",
        size_bytes: 4096,
        kind: "image",
      },
      {
        blob_hash: "",
        filename: "invalid.txt",
      },
      {
        sha256: hash,
        filename: "report.pdf",
        media_type: "application/pdf",
        size_bytes: 12000,
      },
    ],
  });
  assert.equal(parsed.length, 2);
  assert.equal(parsed[0].id, "att1");
  assert.equal(parsed[0].kind, "image");
  assert.equal(parsed[1].filename, "report.pdf");
  assert.equal(parsed[1].kind, "document");
});
