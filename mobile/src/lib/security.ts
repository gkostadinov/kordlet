/** Credential validation stays independent of native storage and UI. */
export function normalizeController(
  input: string,
  allowLocalDevelopment = false,
  developmentBuild = false,
): string {
  let url: URL;
  try {
    url = new URL(input.trim());
  } catch {
    throw new Error("Enter a complete controller address, including https://.");
  }
  if (
    !url.hostname ||
    url.username ||
    url.password ||
    url.search ||
    url.hash ||
    (url.pathname !== "/" && url.pathname !== "")
  ) {
    throw new Error(
      "Use the controller origin only, without credentials, paths or query parameters.",
    );
  }
  const loopback = ["localhost", "127.0.0.1", "[::1]", "::1"].includes(
    url.hostname.toLowerCase(),
  );
  if (
    url.protocol !== "https:" &&
    !(
      url.protocol === "http:" &&
      loopback &&
      allowLocalDevelopment &&
      developmentBuild
    )
  ) {
    throw new Error(
      "A remote controller needs HTTPS. A local HTTP connection is available only in a development build.",
    );
  }
  return url.origin;
}

export function validateToken(input: string): string {
  const token = input.trim();
  // Keep a single SecureStore record comfortably below older iOS keychain limits.
  if (token.length < 20 || token.length > 1024 || /\s/.test(token)) {
    throw new Error(
      "Enter the controller access key supplied by your private installation.",
    );
  }
  return token;
}

export function safeIdentifier(input: string): string {
  if (!/^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/.test(input))
    throw new Error(
      "Use letters, numbers, dots, underscores or hyphens for the machine ID.",
    );
  return input;
}

export function quotaRemaining(value: unknown): number | null {
  return typeof value === "number" &&
    Number.isFinite(value) &&
    value >= 0 &&
    value <= 100
    ? Math.max(0, 100 - value)
    : null;
}

export function errorMessage(error: unknown): string {
  return error instanceof Error
    ? error.message.slice(0, 240)
    : "This action did not complete. Please try again.";
}
