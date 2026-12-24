export function loadStoredBool(key: string, fallback: boolean): boolean {
  try {
    if (typeof localStorage === "undefined") return fallback;
    const raw = localStorage.getItem(key);
    if (raw === "1" || raw === "true") return true;
    if (raw === "0" || raw === "false") return false;
    return fallback;
  } catch {
    return fallback;
  }
}

export function saveStoredBool(key: string, val: boolean): void {
  try {
    if (typeof localStorage === "undefined") return;
    localStorage.setItem(key, val ? "1" : "0");
  } catch {
    // ignore storage errors
  }
}
