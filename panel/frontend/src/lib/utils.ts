import { clsx, type ClassValue } from 'clsx';
import { twMerge } from 'tailwind-merge';

/**
 * Merges Tailwind class names, resolving any conflicts.
 *
 * @param inputs - An array of class names to merge.
 * @returns A string of merged and optimized class names.
 */
export function cn(...inputs: ClassValue[]): string {
  return twMerge(clsx(inputs));
}

// Keep this tab usable when the browser denies persistent storage.
const volatileItems = new Map<string, string | null>();
export const safeStorage = {
  getItem(key: string): string | null {
    if (volatileItems.has(key)) return volatileItems.get(key) ?? null;
    try { return localStorage.getItem(key); } catch { return null; }
  },
  setItem(key: string, value: string) {
    try {
      localStorage.setItem(key, value);
      volatileItems.delete(key);
    } catch { volatileItems.set(key, value); }
  },
  removeItem(key: string) {
    try {
      localStorage.removeItem(key);
      volatileItems.delete(key);
    } catch { volatileItems.set(key, null); }
  },
};

export function requestId(): string {
  if (crypto.randomUUID) return crypto.randomUUID();
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 15) | 64;
  bytes[8] = (bytes[8] & 63) | 128;
  const hex = Array.from(bytes, (v) => v.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function pollWhileVisible(refresh: (initial: boolean) => void, interval: number) {
  let timer: ReturnType<typeof setInterval>;
  let initial = true;
  const change = () => {
    clearInterval(timer);
    if (document.visibilityState === "hidden") return;
    refresh(initial);
    initial = false;
    timer = setInterval(() => refresh(false), interval);
  };
  document.addEventListener("visibilitychange", change);
  change();
  return () => {
    clearInterval(timer);
    document.removeEventListener("visibilitychange", change);
  };
}
