import "../../../branding/theme.css";
import "./styles.css";
import "./i18n";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { App } from "./App";
import { DaemonConnection, createDesktopBootstrapLoader, resolveBootstrap } from "./daemon-client";
import { applyTheme, storedTheme } from "./theme";

applyTheme(storedTheme());

const initialBootstrap = resolveBootstrap();
const bootstrapLoader = createDesktopBootstrapLoader();
const connection = new DaemonConnection(initialBootstrap, bootstrapLoader);

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <App connection={connection} />
  </StrictMode>,
);
