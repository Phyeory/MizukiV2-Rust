// Dashboard entry: page navigation and module start-up.

import "./style.css";
import { initAutofeed } from "./autofeed";
import { initBacktest, refreshBacktests } from "./backtest";
import { toast } from "./format";
import { initLive, refreshSessions } from "./live/page";
import { initSettings, loadDefaults } from "./params";
import { initPortfolio, refreshPortfolio } from "./portfolio";
import { initRecordings, refreshRecorder, refreshViewer } from "./recordings";

const onShow: Record<string, () => Promise<unknown>> = {
  portfolio: refreshPortfolio,
  recorder: refreshRecorder,
  viewer: refreshViewer,
  backtest: refreshBacktests,
  "live-trading": refreshSessions,
};

function show(page: string): void {
  document.querySelectorAll(".page").forEach((p) => p.classList.toggle("active", p.id === `page-${page}`));
  document.querySelectorAll<HTMLElement>(".nav-tab").forEach((t) => t.classList.toggle("active", t.dataset.page === page));
  localStorage.setItem("page", page);
  onShow[page]?.().catch((e) => toast(String(e), true));
}

async function start(): Promise<void> {
  document.querySelectorAll<HTMLElement>(".nav-tab").forEach((t) => t.addEventListener("click", () => show(t.dataset.page ?? "portfolio")));
  await loadDefaults();
  initSettings();
  initPortfolio();
  initRecordings();
  initBacktest();
  await initLive();
  await initAutofeed();
  const page = localStorage.getItem("page") ?? "portfolio";
  show(page in onShow ? page : "portfolio");
}

start().catch((e) => toast(`Start-up failed: ${String(e)}`, true));
