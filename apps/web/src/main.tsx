import "../../../branding/theme.css";
import "./styles.css";
import "./i18n";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import { DaemonConnection, resolveBootstrap } from "./daemon-client";
import { applyTheme, storedTheme } from "./theme";

applyTheme(storedTheme());

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App connection={new DaemonConnection(resolveBootstrap())} />
  </StrictMode>,
);
