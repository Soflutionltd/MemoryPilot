const KEY = "memorypilot.console";

export type Session = {
  baseUrl: string;
  apiKey: string;
  subject: string;
};

// The API key lives for the tab only (sessionStorage), never on disk for
// good. A session older consoles left in localStorage is dropped.
export function loadSession(): Session {
  if (typeof sessionStorage === "undefined") {
    return { baseUrl: "", apiKey: "", subject: "" };
  }
  localStorage.removeItem(KEY);
  try {
    const stored = JSON.parse(sessionStorage.getItem(KEY) ?? "null") as Session | null;
    return stored ?? { baseUrl: "", apiKey: "", subject: "" };
  } catch {
    return { baseUrl: "", apiKey: "", subject: "" };
  }
}

export function saveSession(session: Session): void {
  sessionStorage.setItem(KEY, JSON.stringify(session));
}

export function clearSession(): void {
  sessionStorage.removeItem(KEY);
}
