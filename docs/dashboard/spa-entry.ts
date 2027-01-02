// A tiny typed build entry: import order matters because legacy IIFE modules
// intentionally attach read-only helpers to window.CatPlayStatus.
// No framework runtime, virtual DOM, hydration, router, or dynamic import.
import "./settings-catalog.js";
import "./preferences.js";
import "./viewer.js";
import "./overview.js";
import "./troubleshoot.js";
import "./activity.js";
import "./glitch-timeline.js";
import "./device-response.js";
import "./phone-identifiers.js";
import "./device-events.js";
import "./device-features.js";
import "./support.js";
import "./quick-actions.js";
import "./phone-control.js";

import "./deep-tools.js";
import "./wifi-history.js";
import "./audio-pipeline.js";
import "./audio-negotiation.js";
import "./now-playing.js";
import "./video-bridge.js";
import "./diagnostics.js";
import "./bt-metrics.js";
import "./unknown-protocol.js";
import "./firmware-update.js";
import "./admin.js";
