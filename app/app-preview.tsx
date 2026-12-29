"use client";

import { useState } from "react";

type TabKey = "production" | "staging";
type PaneKey = "local" | "remote";

interface FileItem {
  name: string;
  isFolder: boolean;
  size: string;
  modified: string;
}

interface TransferItem {
  id: string;
  direction: "up" | "down";
  name: string;
  target: string;
  progress: number;
  detail: string;
  speed: string;
  status: "active" | "cancelled";
}

interface PaletteAction {
  id: string;
  label: string;
  shortcut: string;
  run: () => void;
}

const LOCAL_FILES: FileItem[] = [
  { name: "Applications", isFolder: true, size: "--", modified: "Today, 09:41" },
  { name: "Documents", isFolder: true, size: "--", modified: "Yesterday" },
  { name: "design-system", isFolder: true, size: "--", modified: "Jul 17, 18:22" },
  { name: "release-notes.md", isFolder: false, size: "14 KB", modified: "Jul 16, 21:08" },
  { name: "hero-export.webp", isFolder: false, size: "1.8 MB", modified: "Jul 15, 16:42" },
];

const REMOTE_FILES_BY_TAB: Record<TabKey, { host: string; path: string; files: FileItem[] }> = {
  production: {
    host: "prod.example.com",
    path: "/var/www/site",
    files: [
      { name: "..", isFolder: true, size: "--", modified: "--" },
      { name: "assets", isFolder: true, size: "--", modified: "Jul 17, 18:25" },
      { name: "releases", isFolder: true, size: "--", modified: "Jul 16, 08:12" },
      { name: "index.html", isFolder: false, size: "28 KB", modified: "Jul 17, 18:26" },
      { name: "manifest.json", isFolder: false, size: "3 KB", modified: "Jul 17, 18:26" },
    ],
  },
  staging: {
    host: "staging.example.com",
    path: "/srv/staging/app",
    files: [
      { name: "..", isFolder: true, size: "--", modified: "--" },
      { name: "dist", isFolder: true, size: "--", modified: "Today, 10:14" },
      { name: "config.toml", isFolder: false, size: "4 KB", modified: "Today, 09:50" },
      { name: "server.log", isFolder: false, size: "412 KB", modified: "Today, 10:12" },
      { name: "schema.sql", isFolder: false, size: "19 KB", modified: "Yesterday" },
    ],
  },
};

const INITIAL_TRANSFERS: TransferItem[] = [
  {
    id: "upload-hero",
    direction: "up",
    name: "hero-export.webp",
    target: "/var/www/site/assets/hero-export.webp",
    progress: 72,
    detail: "1.3 MB of 1.8 MB",
    speed: "48.6 MB/s",
    status: "active",
  },
  {
    id: "download-log",
    direction: "down",
    name: "access.log",
    target: "~/Downloads/access.log",
    progress: 41,
    detail: "48 MB of 116 MB",
    speed: "62.4 MB/s",
    status: "active",
  },
];

export default function AppPreview() {
  const [activeTab, setActiveTab] = useState<TabKey>("production");
  const [focusedPane, setFocusedPane] = useState<PaneKey>("remote");
  const [selectedLocal, setSelectedLocal] = useState<string>("design-system");
  const [selectedRemote, setSelectedRemote] = useState<string>("releases");
  const [drawerOpen, setDrawerOpen] = useState<boolean>(true);
  const [transfers, setTransfers] = useState<TransferItem[]>(INITIAL_TRANSFERS);
  const [paletteOpen, setPaletteOpen] = useState<boolean>(false);
  const [paletteQuery, setPaletteQuery] = useState<string>("");

  const remoteData = REMOTE_FILES_BY_TAB[activeTab];
  const selectedName = focusedPane === "local" ? selectedLocal : selectedRemote;
  const activeCount = transfers.filter((item) => item.status === "active").length;

  const toggleTransferStatus = (id: string) => {
    setTransfers((current) =>
      current.map((item) =>
        item.id === id
          ? { ...item, status: item.status === "active" ? "cancelled" : "active" }
          : item,
      ),
    );
  };

  const paletteActions: PaletteAction[] = [
    {
      id: "switch-staging",
      label: activeTab === "production" ? "Switch tab to staging" : "Switch tab to production",
      shortcut: "⌘2",
      run: () => {
        const nextTab: TabKey = activeTab === "production" ? "staging" : "production";
        setActiveTab(nextTab);
        setSelectedRemote(nextTab === "production" ? "releases" : "dist");
      },
    },
    {
      id: "toggle-drawer",
      label: drawerOpen ? "Hide transfers drawer" : "Show transfers drawer",
      shortcut: "⌘J",
      run: () => setDrawerOpen((open) => !open),
    },
    {
      id: "focus-pane",
      label: focusedPane === "local" ? "Focus remote pane" : "Focus local pane",
      shortcut: "Tab",
      run: () => setFocusedPane((pane) => (pane === "local" ? "remote" : "local")),
    },
    {
      id: "reset-transfers",
      label: "Resume all paused transfers",
      shortcut: "⌘R",
      run: () => {
        setDrawerOpen(true);
        setTransfers((current) => current.map((item) => ({ ...item, status: "active" })));
      },
    },
  ];

  const filteredActions = paletteActions.filter((action) => {
    const query = paletteQuery.trim().toLowerCase();
    if (!query) return true;
    return action.label.toLowerCase().includes(query);
  });

  return (
    <div className="app-preview" aria-label="Interactive macSFTP workspace preview">
      <div className="window-titlebar">
        <div className="traffic-lights" aria-hidden="true">
          <i className="tl-close" />
          <i className="tl-min" />
          <i className="tl-max" />
        </div>

        <div className="window-tabs" role="tablist" aria-label="Connections">
          <button
            type="button"
            role="tab"
            aria-selected={activeTab === "production"}
            className={`window-tab ${activeTab === "production" ? "active-tab" : ""}`}
            onClick={() => {
              setActiveTab("production");
              setSelectedRemote("releases");
            }}
          >
            <b className="online-dot" />
            <span>production</span>
            <small aria-hidden="true">×</small>
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={activeTab === "staging"}
            className={`window-tab ${activeTab === "staging" ? "active-tab" : ""}`}
            onClick={() => {
              setActiveTab("staging");
              setSelectedRemote("dist");
            }}
          >
            <b className={activeTab === "staging" ? "online-dot" : ""} />
            <span>staging</span>
            <small aria-hidden="true">×</small>
          </button>
        </div>

        <div className="titlebar-right">
          <div className="mobile-pane-switch" role="tablist" aria-label="Switch pane">
            <button
              type="button"
              role="tab"
              aria-selected={focusedPane === "local"}
              className={focusedPane === "local" ? "is-active" : ""}
              onClick={() => setFocusedPane("local")}
            >
              Local
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={focusedPane === "remote"}
              className={focusedPane === "remote" ? "is-active" : ""}
              onClick={() => setFocusedPane("remote")}
            >
              Remote
            </button>
          </div>
          <button
            type="button"
            className={`command-hint ${paletteOpen ? "command-hint-open" : ""}`}
            aria-expanded={paletteOpen}
            aria-label="Toggle command palette"
            onClick={() => {
              setPaletteOpen((open) => !open);
              setPaletteQuery("");
            }}
          >
            ⇧⌘ P
          </button>
        </div>
      </div>

      <div className={`pane-grid pane-focus-${focusedPane}`}>
        <section
          className={`file-pane pane-local ${focusedPane === "local" ? "file-pane-active" : ""}`}
          onClick={() => setFocusedPane("local")}
        >
          <div className="pane-toolbar">
            <span className="pane-label">Local</span>
            <div className="path-field">
              <span className="path-icon" aria-hidden="true">
                ⌂
              </span>
              <span>~/Projects/macSFTP/site</span>
            </div>
            <span className="toolbar-action" aria-hidden="true">
              ↻
            </span>
          </div>
          <div className="file-header file-row">
            <span>Name</span>
            <span className="col-right">Size</span>
            <span>Modified</span>
          </div>
          <div className="file-list">
            {LOCAL_FILES.map((file) => {
              const isSelected = selectedLocal === file.name;
              return (
                <button
                  type="button"
                  key={`local-${file.name}`}
                  className={`file-row file-row-btn ${isSelected ? "selected-row" : ""}`}
                  onClick={() => {
                    setFocusedPane("local");
                    setSelectedLocal(file.name);
                  }}
                >
                  <span className="file-name">
                    <span className={`file-icon ${file.isFolder ? "is-folder" : ""}`} aria-hidden="true">
                      {file.isFolder ? "▸" : "·"}
                    </span>
                    <span>{file.name}</span>
                  </span>
                  <span className="col-right tabular">{file.size}</span>
                  <span className="tabular">{file.modified}</span>
                </button>
              );
            })}
          </div>
        </section>

        <section
          className={`file-pane pane-remote ${focusedPane === "remote" ? "file-pane-active" : ""}`}
          onClick={() => setFocusedPane("remote")}
        >
          <div className="pane-toolbar">
            <span className="pane-label">Remote</span>
            <div className="path-field">
              <span className="path-dot" aria-hidden="true" />
              <span>{`${remoteData.host} ${remoteData.path}`}</span>
            </div>
            <span className="toolbar-action" aria-hidden="true">
              ↻
            </span>
          </div>
          <div className="file-header file-row">
            <span>Name</span>
            <span className="col-right">Size</span>
            <span>Modified</span>
          </div>
          <div className="file-list">
            {remoteData.files.map((file) => {
              const isSelected = selectedRemote === file.name;
              return (
                <button
                  type="button"
                  key={`remote-${activeTab}-${file.name}`}
                  className={`file-row file-row-btn ${isSelected ? "selected-row" : ""}`}
                  onClick={() => {
                    setFocusedPane("remote");
                    setSelectedRemote(file.name);
                  }}
                >
                  <span className="file-name">
                    <span className={`file-icon ${file.isFolder ? "is-folder" : ""}`} aria-hidden="true">
                      {file.isFolder ? "▸" : "·"}
                    </span>
                    <span>{file.name}</span>
                  </span>
                  <span className="col-right tabular">{file.size}</span>
                  <span className="tabular">{file.modified}</span>
                </button>
              );
            })}
          </div>
        </section>
      </div>

      <div className="transfer-drawer">
        <div className="transfer-heading">
          <span>
            <b>Transfers</b>
            <span className="transfer-count tabular">
              {activeCount > 0 ? `${activeCount} active` : "Idle"}
            </span>
          </span>
          <button
            type="button"
            className="drawer-toggle"
            aria-expanded={drawerOpen}
            onClick={() => setDrawerOpen((open) => !open)}
          >
            {drawerOpen ? "Hide" : "Show"}
          </button>
        </div>

        {drawerOpen &&
          transfers.map((item) => {
            const isCancelled = item.status === "cancelled";
            return (
              <div className={`transfer-row ${isCancelled ? "dim-transfer" : ""}`} key={item.id}>
                <span className="transfer-direction" aria-hidden="true">
                  {item.direction === "up" ? "↑" : "↓"}
                </span>
                <span className="transfer-copy">
                  <b>{item.name}</b>
                  <small>{item.target}</small>
                </span>
                <span className="transfer-progress">
                  <i>
                    <b style={{ width: `${item.progress}%` }} />
                  </i>
                  <small className="tabular">{isCancelled ? "Cancelled" : item.detail}</small>
                </span>
                <span className="transfer-speed tabular">
                  {isCancelled ? "Paused" : item.speed}
                </span>
                <button
                  type="button"
                  className="transfer-action-btn"
                  aria-label={isCancelled ? `Retry ${item.name}` : `Cancel ${item.name}`}
                  onClick={() => toggleTransferStatus(item.id)}
                >
                  {isCancelled ? "↻" : "×"}
                </button>
              </div>
            );
          })}
      </div>

      <div className="status-bar">
        <span className="status-left">
          <b className="online-dot" />
          <span>Connected to {activeTab}</span>
          <span className="status-sep" aria-hidden="true" />
          <span>{selectedName} selected</span>
        </span>
        <span className="tabular">2.4 GB free</span>
      </div>

      {paletteOpen && (
        <div
          className="palette-backdrop"
          role="dialog"
          aria-label="Command palette"
          onClick={() => setPaletteOpen(false)}
        >
          <div className="palette-dialog" onClick={(event) => event.stopPropagation()}>
            <input
              type="text"
              className="palette-input"
              placeholder="Type a command..."
              value={paletteQuery}
              onChange={(event) => setPaletteQuery(event.target.value)}
              autoFocus
            />
            <div className="palette-results">
              {filteredActions.length > 0 ? (
                filteredActions.map((action) => (
                  <button
                    type="button"
                    key={action.id}
                    className="palette-item"
                    onClick={() => {
                      action.run();
                      setPaletteOpen(false);
                    }}
                  >
                    <span>{action.label}</span>
                    <kbd>{action.shortcut}</kbd>
                  </button>
                ))
              ) : (
                <div className="palette-empty">No matching commands</div>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
