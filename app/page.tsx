import Image from "next/image";
import Motion from "./motion";

const localFiles = [
  ["Applications", "Folder", "—", "Today, 09:41"],
  ["Documents", "Folder", "—", "Yesterday"],
  ["design-system", "Folder", "—", "Jul 17, 18:22"],
  ["release-notes.md", "Markdown", "14 KB", "Jul 16, 21:08"],
  ["hero-export.webp", "Image", "1.8 MB", "Jul 15, 16:42"],
];

const remoteFiles = [
  ["..", "Parent", "—", "—"],
  ["assets", "Folder", "—", "Jul 17, 18:25"],
  ["releases", "Folder", "—", "Jul 16, 08:12"],
  ["index.html", "HTML", "28 KB", "Jul 17, 18:26"],
  ["manifest.json", "JSON", "3 KB", "Jul 17, 18:26"],
];

const capabilities = [
  {
    number: "01",
    title: "Two places. One workspace.",
    body: "Browse local and remote files side by side. Navigate, filter, sort, rename, and move without losing your place.",
  },
  {
    number: "02",
    title: "Transfers stay visible.",
    body: "Plan uploads and downloads, follow live progress, resolve conflicts, cancel work, and retry failures from one drawer.",
  },
  {
    number: "03",
    title: "Trust is a decision.",
    body: "Unknown host keys ask for confirmation. Mismatches stop the connection. Passwords and passphrases stay in macOS Keychain.",
  },
];

function FilePane({
  label,
  path,
  files,
  active = false,
}: {
  label: string;
  path: string;
  files: string[][];
  active?: boolean;
}) {
  return (
    <section className={`file-pane ${active ? "file-pane-active" : ""}`}>
      <div className="pane-toolbar">
        <span className="pane-label">{label}</span>
        <div className="path-field">
          <span className="path-lock" aria-hidden="true">{active ? "●" : "⌂"}</span>
          <span>{path}</span>
        </div>
        <span className="toolbar-action" aria-hidden="true">↻</span>
      </div>
      <div className="file-header file-row">
        <span>Name</span><span>Kind</span><span>Size</span><span>Modified</span>
      </div>
      <div className="file-list">
        {files.map((file, index) => (
          <div className={`file-row ${index === 2 ? "selected-row" : ""}`} key={`${label}-${file[0]}`}>
            <span className="file-name">
              <span className="file-icon" aria-hidden="true">{file[1] === "Folder" || file[1] === "Parent" ? "▰" : "▤"}</span>
              {file[0]}
            </span>
            <span>{file[1]}</span><span>{file[2]}</span><span>{file[3]}</span>
          </div>
        ))}
      </div>
    </section>
  );
}

function AppPreview() {
  return (
    <div className="app-preview" aria-label="macSFTP workspace preview">
      <div className="window-titlebar">
        <div className="traffic-lights" aria-hidden="true"><i /><i /><i /></div>
        <div className="window-tabs">
          <span className="window-tab active-tab"><b className="online-dot" /> production <small>×</small></span>
          <span className="window-tab"><b /> staging <small>×</small></span>
          <span className="new-tab" aria-hidden="true">＋</span>
        </div>
        <span className="command-hint">⇧⌘ P</span>
      </div>
      <div className="pane-grid">
        <FilePane label="LOCAL" path="~/Projects/macSFTP/site" files={localFiles} />
        <FilePane label="REMOTE" path="sftp.example.com /var/www/site" files={remoteFiles} active />
      </div>
      <div className="transfer-drawer">
        <div className="transfer-heading"><span><b>Transfers</b><em>2 active</em></span><span>Hide ⌄</span></div>
        <div className="transfer-row">
          <span className="transfer-direction">↑</span>
          <span className="transfer-copy"><b>hero-export.webp</b><small>/assets/hero-export.webp</small></span>
          <span className="transfer-progress"><i><b style={{ width: "68%" }} /></i><small>1.2 MB of 1.8 MB</small></span>
          <span className="transfer-speed">4.8 MB/s</span><span>×</span>
        </div>
        <div className="transfer-row dim-transfer">
          <span className="transfer-direction">↓</span>
          <span className="transfer-copy"><b>access.log</b><small>~/Downloads/access.log</small></span>
          <span className="transfer-progress"><i><b style={{ width: "36%" }} /></i><small>42 MB of 116 MB</small></span>
          <span className="transfer-speed">8.2 MB/s</span><span>×</span>
        </div>
      </div>
      <div className="status-bar"><span><b className="online-dot" /> Connected · production</span><span>2 selected · 2.4 GB free</span></div>
    </div>
  );
}

export default function Home() {
  return (
    <main>
      <Motion />
      <nav className="site-nav" aria-label="Primary navigation">
        <a className="brand" href="#top" aria-label="macSFTP home">
          <Image src="/app-icon.png" alt="" width={34} height={34} priority unoptimized />
          <span>macSFTP</span>
        </a>
        <div className="nav-links">
          <a href="#capabilities">Capabilities</a>
          <a href="#principles">Principles</a>
          <a href="#build">Build</a>
        </div>
        <a className="nav-cta" href="https://github.com/thenicealex/macSFTP/releases/latest">Get macSFTP <span>↗</span></a>
      </nav>

      <header className="hero" id="top">
        <div className="transfer-orbit" aria-hidden="true">
          <div className="orbit orbit-one" /><div className="orbit orbit-two" /><div className="orbit orbit-three" />
          <span className="orbit-node local-node">⌘<small>LOCAL</small></span>
          <span className="orbit-node remote-node">▤<small>REMOTE</small></span>
          <span className="packet packet-one">.txt</span><span className="packet packet-two">.zip</span><span className="packet packet-three">.rs</span>
          <div className="orbit-center"><Image src="/app-icon.png" alt="" width={68} height={68} priority unoptimized /></div>
        </div>
        <div className="hero-kicker"><span>Native macOS</span><i /> Built in Rust</div>
        <h1><span>Your files.</span><br /><em>Across the wire.</em></h1>
        <p className="hero-copy">A focused SFTP client for macOS. Browse locally and remotely, move files with confidence, and keep every connection decision explicit.</p>
        <div className="hero-actions">
          <a className="primary-button" href="#workspace">Explore the workspace <span>↘</span></a>
          <span className="release-note">Open source · MIT<br /><small>Build from source</small></span>
        </div>
        <div className="hero-bottom"><span>SFTP / SSH / KEYCHAIN</span><a href="#workspace">SCROLL TO EXPLORE <span>↓</span></a><span>OPEN SOURCE · MIT</span></div>
      </header>

      <section className="workspace-stage" id="workspace">
        <div className="stage-label"><span>THE WORKSPACE</span><span>Local ↔ Remote</span></div>
        <div className="workspace-reveal" data-reveal><AppPreview /></div>
      </section>

      <section className="capabilities" id="capabilities">
        <div className="section-intro" data-reveal>
          <span className="eyebrow">BUILT FOR THE WORK</span>
          <h2>Fast paths.<br />Clear states.</h2>
          <p>macSFTP keeps the whole job in one window: connection tabs up top, file panes at the center, transfers below.</p>
        </div>
        <div className="capability-list">
          {capabilities.map((capability) => (
            <article key={capability.number} data-reveal>
              <span>{capability.number}</span>
              <div><h3>{capability.title}</h3><p>{capability.body}</p></div>
              <i aria-hidden="true">↗</i>
            </article>
          ))}
        </div>
      </section>

      <section className="principles" id="principles">
        <div className="principles-copy" data-reveal>
          <span className="eyebrow">DESIGNED TO STAY OUT OF THE WAY</span>
          <h2>Native where it matters.<br /><em>Explicit where it counts.</em></h2>
        </div>
        <div className="principle-grid">
          <div data-reveal><span>⌘</span><h3>Keyboard ready</h3><p>Stable actions, practical shortcuts, and a command palette keep repeat work quick.</p></div>
          <div data-reveal><span>◇</span><h3>Multiple contexts</h3><p>Keep separate servers in tabs or open another window while transfers remain visible.</p></div>
          <div data-reveal><span>✓</span><h3>Security by default</h3><p>OpenSSH-compatible host verification and Keychain-backed credentials protect the connection path.</p></div>
          <div data-reveal><span>↕</span><h3>Transfer control</h3><p>Progress, conflicts, cancellation, and retries are first-class states—not background surprises.</p></div>
        </div>
      </section>

      <section className="build-section" id="build" data-reveal>
        <div>
          <span className="eyebrow">OPEN SOURCE · MACOS</span>
          <h2>Built close to the metal.</h2>
        </div>
        <p>GPUI drives the native interface. russh and russh-sftp handle asynchronous SSH and SFTP. The result is a compact desktop tool engineered for responsive, observable file work.</p>
        <div className="build-tags"><span>Rust</span><span>GPUI</span><span>russh</span><span>Tokio</span></div>
      </section>

      <footer>
        <a className="brand footer-brand" href="#top"><Image src="/app-icon.png" alt="" width={32} height={32} unoptimized /><span>macSFTP</span></a>
        <p>A native macOS SFTP client.</p>
        <a href="#top">Back to top ↑</a>
      </footer>
      <div className="footer-wordmark" aria-hidden="true">macSFTP<span>↗</span></div>
    </main>
  );
}
