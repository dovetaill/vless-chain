export class ApiError extends Error {
  constructor(message: string, public status: number, public unreadable = false) { super(message); }
}
export function isAmbiguousError(error: unknown): boolean {
  return !(error instanceof ApiError) || error.unreadable ||
    error.status >= 500 || error.status === 408 || error.status === 429;
}
export function remoteApi(remote: string): typeof api {
  return (path, method = 'GET', body, signal) => api(`/fleet/${encodeURIComponent(remote)}/forward`, 'POST', { path, method, body }, signal);
}
export async function api<T>(path: string, method = 'GET', body?: unknown, signal?: AbortSignal): Promise<T> {
  const remote = new URLSearchParams(location.search).get('remote');
  if (remote && !path.startsWith('/fleet') && !path.startsWith('/auth/') && !['/login', '/logout', '/federation/login'].includes(path)) {
    body = { path, method, body };
    path = `/fleet/${encodeURIComponent(remote)}/forward`;
    method = 'POST';
  }
  const response = await fetch('/api' + path, {
    method, credentials: 'same-origin', signal,
    headers: { 'Content-Type': 'application/json', 'X-Chain-Request': '1' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  let result;
  try { result = JSON.parse(text); }
  catch { throw new ApiError(`服务器返回了无法读取的响应 (${response.status})`, response.status, true); }
  if (!response.ok) {
    throw new ApiError(result?.error || `请求失败 (${response.status})`, response.status);
  }
  return result;
}
