"use client";

import { useState } from "react";

type TabKey = "production" | "staging";
type PaneKey = "local" | "remote";

interface FileItem {
  name: string;
  kind: string;
  size: string;
  modified: string;
}

const LOCAL_FILES: FileItem[] = [
  { name: "Applications", kind: "Folder", size: "—", modified: "Today, 09:41" },
  { name: "Documents", kind: "Folder", size: "—", modified: "Yesterday" },
  { name: "design-system", kind: "Folder", size: "—", modified: "Jul 17, 18:22" },
  { name: "release-notes.md", kind: "Markdown", size: "14 KB", modified: "Jul 16, 21:08" },
  { name: "hero-export.webp", kind: "Image", size: "1.8 MB", modified: "Jul 15, 16:42" },
];

const REMOTE_FILES_BY_TAB: Record<TabKey, { path: string; files: FileItem[] }> = {
  production: {
    path: "/var/www/site",
    files: [
      { name: "..", kind: "Parent", size: "—", modified: "—" },
      { name: "assets", kind: "Folder", size: "—", modified: "Jul 17, 18:25" },
      { name: "releases", kind: "Folder", size: "—", modified: "Jul 16, 08:12" },
      { name: "index.html", kind: "HTML", size: "28 KB", modified: "Jul 17, 18:26" },
      { name: "manifest.json", kind: "JSON", size: "3 KB", modified: "Jul 17, 18:26" },
    ],
  },
  staging: {
    path: "/srv/staging/app",
    files: [
      { name: "..", kind: "Parent", size: "—", modified: "—" },
      { name: "dist", kind: "Folder", size: "—", modified: "Today, 10:14" },
      { name: "config.toml", kind: "TOML", size: "4 KB", modified: "Today, 09:50" },
      { name: "server.log", kind: "Log", size: "412 KB", modified: "Today, 10:12" },
      { name: "schema.sql", kind: "SQL", size: "19 KB", modified: "Yesterday" },
    ],
  },
};

export default function AppPreview() {
  const [activeTab, setActiveTab] = useState<TabKey>("production");
  const [focusedPane, setFocusedPane] = useState<PaneKey>("remote");
  const [selectedLocal, setSelectedLocal] = useState<string>("design-system");
  const [selectedRemote, setSelectedRemote] = useState<string>("releases");

  const remoteData = REMOTE_FILES_BY_TAB[activeTab];
  const selectedName = focusedPane === "local" ? selectedLocal : selectedRemote;

  return (
    <div className="app-preview" aria-label="macSFTP workspace preview">
      <div className="window-titlebar">
        <div className="traffic-lights" aria-hidden="true">
          <i />
          <i />
          <i />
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
          <span className="new-tab" aria-hidden="true">
            +
          </span>
        </div>
        <span className="command-hint">⇧⌘ P</span>
      </div>

      <div className="pane-grid">
        <section
          className={`file-pane ${focusedPane === "local" ? "file-pane-active" : ""}`}
          onClick={() => setFocusedPane("local")}
        >
          <div className="pane-toolbar">
            <span className="pane-label">Local</span>
            <div className="path-field">
              <span className="path-lock" aria-hidden="true">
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
            <span>Kind</span>
            <span className="col-right">Size</span>
            <span>Modified</span>
          </div>
          <div className="file-list">
            {LOCAL_FILES.map((file) => {
              const isSelected = selectedLocal === file.name;
              const isFolder = file.kind === "Folder";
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
                    <span className={`file-icon ${isFolder ? "is-folder" : ""}`} aria-hidden="true">
                      {isFolder ? "▸" : "·"}
                    </span>
                    <span>{file.name}</span>
                  </span>
                  <span>{file.kind}</span>
                  <span className="col-right tabular">{file.size}</span>
                  <span className="tabular">{file.modified}</span>
                </button>
              );
            })}
          </div>
        </section>

        <section
          className={`file-pane ${focusedPane === "remote" ? "file-pane-active" : ""}`}
          onClick={() => setFocusedPane("remote")}
        >
          <div className="pane-toolbar">
            <span className="pane-label">Remote</span>
            <div className="path-field">
              <span className="path-lock" aria-hidden="true">
                ●
              </span>
              <span>{`${activeTab}.example.com ${remoteData.path}`}</span>
            </div>
            <span className="toolbar-action" aria-hidden="true">
              ↻
            </span>
          </div>
          <div className="file-header file-row">
            <span>Name</span>
            <span>Kind</span>
            <span className="col-right">Size</span>
            <span>Modified</span>
          </div>
          <div className="file-list">
            {remoteData.files.map((file) => {
              const isSelected = selectedRemote === file.name;
              const isFolder = file.kind === "Folder" || file.kind === "Parent";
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
                    <span className={`file-icon ${isFolder ? "is-folder" : ""}`} aria-hidden="true">
                      {isFolder ? "▸" : "·"}
                    </span>
                    <span>{file.name}</span>
                  </span>
                  <span>{file.kind}</span>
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
            <span className="transfer-count">2 active</span>
          </span>
          <span>Hide ⌄</span>
        </div>
        <div className="transfer-row">
          <span className="transfer-direction">↑</span>
          <span className="transfer-copy">
            <b>hero-export.webp</b>
            <small>/assets/hero-export.webp</small>
          </span>
          <span className="transfer-progress">
            <i>
              <b style={{ width: "68%" }} />
            </i>
            <small className="tabular">1.2 MB of 1.8 MB</small>
          </span>
          <span className="transfer-speed tabular">4.8 MB/s</span>
          <span className="transfer-cancel" aria-hidden="true">
            ×
          </span>
        </div>
        <div className="transfer-row dim-transfer">
          <span className="transfer-direction">↓</span>
          <span className="transfer-copy">
            <b>access.log</b>
            <small>~/Downloads/access.log</small>
          </span>
          <span className="transfer-progress">
            <i>
              <b style={{ width: "36%" }} />
            </i>
            <small className="tabular">42 MB of 116 MB</small>
          </span>
          <span className="transfer-speed tabular">8.2 MB/s</span>
          <span className="transfer-cancel" aria-hidden="true">
            ×
          </span>
        </div>
      </div>

      <div className="status-bar">
        <span className="status-left">
          <b className="online-dot" />
          <span>Connected · {activeTab}</span>
          <span className="status-sep" aria-hidden="true" />
          <span>{selectedName} selected</span>
        </span>
        <span className="tabular">2.4 GB free</span>
      </div>
    </div>
  );
}
