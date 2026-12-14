// Minimal pub/sub for WebSocket events that deeply nested panels (e.g. the Review
// Console check strip) want to observe without threading props through App.tsx.

type Listener = (event: { type: string; [key: string]: unknown }) => void;

const listeners = new Set<Listener>();

export function emitServerEvent(event: { type: string; [key: string]: unknown }): void {
  for (const fn of listeners) {
    try {
      fn(event);
    } catch (err) {
      console.error("server event listener failed", err);
    }
  }
}

/** Subscribes to server events; returns an unsubscribe function. */
export function onServerEvent(fn: Listener): () => void {
  listeners.add(fn);
  return () => {
    listeners.delete(fn);
  };
}
