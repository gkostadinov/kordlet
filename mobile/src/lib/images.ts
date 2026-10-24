import type { Artifact } from "./types";

export const MAX_PREVIEW_BYTES = 4 * 1024 * 1024;
const imageTypes = new Set(["image/png", "image/jpeg", "image/webp"]);

export function validateImageArtifact(runId: string, artifact: Artifact): void {
  if (artifact.run_id !== runId || !/^artifact-[a-f0-9]{32}$/.test(artifact.id))
    throw new Error("This evidence does not belong to the selected run.");
  if (artifact.kind !== "image" || !imageTypes.has(artifact.mime))
    throw new Error("This evidence has no supported image preview.");
  if (!Number.isInteger(artifact.size) || artifact.size < 1 || artifact.size > MAX_PREVIEW_BYTES)
    throw new Error("This image exceeds the 4 MB mobile preview limit.");
  if (!/^[a-f0-9]{64}$/.test(artifact.sha256))
    throw new Error("The recorded image checksum is unavailable.");
}

export function imageDataURI(bytes: Uint8Array, mime: string): string {
  if (!bytes.length || bytes.length > MAX_PREVIEW_BYTES || !imageTypes.has(mime))
    throw new Error("Image data is unavailable or exceeds the preview limit.");
  const png = [137, 80, 78, 71, 13, 10, 26, 10].every((value, i) => bytes[i] === value);
  const jpeg = bytes[0] === 255 && bytes[1] === 216 && bytes[2] === 255;
  const webp = String.fromCharCode(...bytes.slice(0, 4)) === "RIFF" && String.fromCharCode(...bytes.slice(8, 12)) === "WEBP";
  if (!(mime === "image/png" && png || mime === "image/jpeg" && jpeg || mime === "image/webp" && webp))
    throw new Error("The image format does not match its recorded type.");
  const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const chunks: string[] = [];
  for (let offset = 0; offset < bytes.length; offset += 12288) {
    let chunk = "";
    const end = Math.min(bytes.length, offset + 12288);
    for (let i = offset; i < end; i += 3) {
      const value = (bytes[i] << 16) | ((bytes[i + 1] ?? 0) << 8) | (bytes[i + 2] ?? 0);
      chunk += alphabet[value >>> 18] + alphabet[(value >>> 12) & 63] + (i + 1 < bytes.length ? alphabet[(value >>> 6) & 63] : "=") + (i + 2 < bytes.length ? alphabet[value & 63] : "=");
    }
    chunks.push(chunk);
  }
  return `data:${mime};base64,${chunks.join("")}`;
}
