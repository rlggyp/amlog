import { auth } from "./auth.svelte";

let promptToken: (() => Promise<boolean>) | null = null;

export function setTokenPrompt(handler: () => Promise<boolean>) {
  promptToken = handler;
}

export async function api(
  path: string,
  params?: URLSearchParams,
  signal?: AbortSignal
): Promise<Response> {
  const url = new URL(path, location.origin);
  if (params) {
    for (const [key, value] of params) url.searchParams.append(key, value);
  }
  const headers: Record<string, string> = {};
  if (auth.token) headers.Authorization = `Bearer ${auth.token}`;

  const res = await fetch(url, { headers, signal });
  if (res.status === 401) {
    if (promptToken && (await promptToken())) return api(path, params, signal);
    throw new Error("Unauthorized");
  }
  if (!res.ok) {
    let message = `${res.status} ${res.statusText}`;
    try {
      const body = await res.json();
      if (body.message) message = body.message;
    } catch {
      // Non-JSON error body; keep the status line.
    }
    throw new Error(message);
  }
  return res;
}
