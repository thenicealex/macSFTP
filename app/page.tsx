import Image from "next/image";
import AppPreview from "./app-preview";
import Motion from "./motion";

const capabilities = [
  {
    title: "Two places. One workspace.",
    body: "Browse local and remote files side by side. Navigate, filter, sort, rename, and move without losing your place.",
  },
  {
    title: "Transfers stay visible.",
    body: "Plan uploads and downloads, follow live progress, resolve conflicts, cancel work, and retry failures from one drawer.",
  },
  {
    title: "Trust is a decision.",
    body: "Unknown host keys ask for confirmation. Mismatches stop the connection. Passwords and passphrases stay in macOS Keychain.",
  },
];

const principles = [
  {
    symbol: "⌘",
    title: "Keyboard ready",
    body: "Stable actions, practical shortcuts, and a command palette keep repeat work quick.",
  },
  {
    symbol: "◇",
    title: "Multiple contexts",
    body: "Keep separate servers in tabs or open another window while transfers remain visible.",
  },
  {
    symbol: "✓",
    title: "Security by default",
    body: "OpenSSH-compatible host verification and Keychain-backed credentials protect the connection path.",
  },
  {
    symbol: "↕",
    title: "Transfer control",
    body: "Progress, conflicts, cancellation, and retries are first-class states, never background surprises.",
  },
];

const stack = [
  { name: "Rust", role: "Core state machines and memory-safe systems layer" },
  { name: "GPUI", role: "GPU-accelerated native macOS interface" },
  { name: "russh", role: "Asynchronous SSH transport and authentication" },
  { name: "Tokio", role: "Concurrent SFTP sessions and pipelined transfers" },
];

export default function Home() {
  return (
    <main id="top">
      <Motion />
      <nav className="site-nav" aria-label="Primary navigation">
        <a className="brand" href="#top" aria-label="macSFTP home">
          <Image src="/app-icon.png" alt="" width={30} height={30} priority unoptimized />
          <span>macSFTP</span>
        </a>
        <div className="nav-links">
          <a href="#workspace">Workspace</a>
          <a href="#capabilities">Capabilities</a>
          <a href="#principles">Principles</a>
          <a href="#build">Architecture</a>
        </div>
        <a className="nav-cta" href="https://github.com/thenicealex/macSFTP/releases/latest">
          Get macSFTP <span aria-hidden="true">↗</span>
        </a>
      </nav>

      <header className="hero">
        <h1>Your files, across the wire.</h1>
        <p className="hero-copy">
          A focused SFTP client for macOS. Browse locally and remotely, move files with confidence,
          and keep every connection decision explicit.
        </p>
        <div className="hero-actions">
          <a className="primary-button" href="https://github.com/thenicealex/macSFTP/releases/latest">
            Download for macOS <span aria-hidden="true">↘</span>
          </a>
          <span className="release-note">Open source · MIT · Build from source</span>
        </div>

        <section className="workspace-stage" id="workspace" aria-label="Interactive workspace preview">
          <div className="stage-label">
            <span>THE WORKSPACE</span>
            <span>Local ↔ Remote</span>
          </div>
          <div className="workspace-reveal" data-reveal>
            <AppPreview />
          </div>
        </section>
      </header>

      <section className="capabilities" id="capabilities">
        <div className="section-intro" data-reveal>
          <h2>Fast paths. Clear states.</h2>
          <p>
            macSFTP keeps the whole job in one window: connection tabs up top, file panes at the
            center, transfers below.
          </p>
        </div>
        <div className="capability-list">
          {capabilities.map((capability) => (
            <article key={capability.title} data-reveal>
              <div>
                <h3>{capability.title}</h3>
                <p>{capability.body}</p>
              </div>
              <span className="capability-arrow" aria-hidden="true">
                ↗
              </span>
            </article>
          ))}
        </div>
      </section>

      <section className="principles" id="principles">
        <div className="principles-inner">
          <div className="principles-copy" data-reveal>
            <h2>Native where it matters. Explicit where it counts.</h2>
          </div>
          <div className="principle-grid">
            {principles.map((item) => (
              <div className="principle-cell" key={item.title} data-reveal>
                <span className="principle-glyph" aria-hidden="true">
                  {item.symbol}
                </span>
                <h3>{item.title}</h3>
                <p>{item.body}</p>
              </div>
            ))}
          </div>
        </div>
      </section>

      <section className="build-section" id="build" data-reveal>
        <div className="build-lead">
          <h2>Built close to the metal.</h2>
          <p>
            GPUI drives the native interface while russh and russh-sftp handle asynchronous SSH and
            SFTP. The result is a compact desktop tool engineered for responsive, observable file
            work.
          </p>
        </div>
        <dl className="build-spec">
          {stack.map((item) => (
            <div className="build-row" key={item.name}>
              <dt>{item.name}</dt>
              <dd>{item.role}</dd>
            </div>
          ))}
        </dl>
      </section>

      <footer className="site-footer">
        <div className="footer-bar">
          <a className="brand footer-brand" href="#top">
            <Image src="/app-icon.png" alt="" width={28} height={28} unoptimized />
            <span>macSFTP</span>
          </a>
          <p>A native macOS SFTP client.</p>
          <a className="back-top" href="#top">
            Back to top ↑
          </a>
        </div>
        <div className="footer-wordmark" aria-hidden="true">
          macSFTP<span>↗</span>
        </div>
      </footer>
    </main>
  );
}
