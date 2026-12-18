import { render } from "solid-js/web";
import "@fontsource-variable/geist";
import "@fontsource-variable/geist-mono";
import "katex/dist/katex.min.css";
import App from "./App";
import { initTheme } from "./themes";
import {
  captureApiTokenFromUrl,
  capturePairCodeFromUrl,
  installApiFetchInterceptor,
} from "./utils/apiAuth";
import "./styles.css";
import "./styles/blueprint.css";
import "./styles/tactile.css";

initTheme();
captureApiTokenFromUrl();
capturePairCodeFromUrl();
installApiFetchInterceptor();

if (typeof navigator !== "undefined" && "serviceWorker" in navigator) {
  const hadController = Boolean(navigator.serviceWorker.controller);
  let reloaded = false;
  navigator.serviceWorker.addEventListener("controllerchange", () => {
    if (hadController && !reloaded) {
      reloaded = true;
      window.location.reload();
    }
  });
}

const root = document.getElementById("root");
if (root) {
  render(() => <App />, root);
}
