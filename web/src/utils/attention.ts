// Browser-local preferences for signalling that a thread is waiting on the user.
import { createSignal } from "solid-js";
import { loadStoredBool, saveStoredBool } from "./storedBool";

const NOTIFY_KEY = "args0.notify_waiting";
const TAB_HIGHLIGHT_KEY = "args0.tab_highlight";

const permitted = () =>
  typeof Notification !== "undefined" && Notification.permission === "granted";

const [notificationsOn, setNotifications] = createSignal(
  loadStoredBool(NOTIFY_KEY, false) && permitted()
);
const [tabHighlightOn, setTabHighlight] = createSignal(
  loadStoredBool(TAB_HIGHLIGHT_KEY, true)
);
export { notificationsOn, tabHighlightOn };

export function setTabHighlightOn(on: boolean): void {
  setTabHighlight(on);
  saveStoredBool(TAB_HIGHLIGHT_KEY, on);
}

/** Asks for browser permission when enabling. Returns why it stayed off, or null. */
export async function setNotificationsOn(on: boolean): Promise<string | null> {
  if (on && (typeof Notification === "undefined" || !window.isSecureContext)) {
    return "Notifications need a supported browser and HTTPS or localhost.";
  }
  if (on && (await Notification.requestPermission()) !== "granted") {
    return "Notifications are blocked. Allow them for this site in your browser settings.";
  }
  setNotifications(on);
  saveStoredBool(NOTIFY_KEY, on);
  return null;
}

/** `id` is the notification tag, so several open tabs show it only once. */
export function showThreadNotification(
  id: string,
  title: string,
  body: string,
  onOpen: () => void
): void {
  if (!permitted()) return;
  const options = { body, tag: id, icon: "/favicon.svg" };
  try {
    const n = new Notification(title, options);
    n.onclick = () => {
      window.focus();
      n.close();
      onOpen();
    };
  } catch {
    // Android only allows notifications through the service worker.
    // shortcut: tapping these does not open the thread, add a notificationclick handler if needed.
    void navigator.serviceWorker
      ?.getRegistration()
      .then((reg) => reg?.showNotification(title, options))
      .catch(() => {});
  }
}
