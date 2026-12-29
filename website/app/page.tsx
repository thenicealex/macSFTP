import Image from "next/image";
import AppPreview from "./app-preview";
import Motion from "./motion";

const capabilities = [
  {
    title: "Two places. One workspace.",
    body: "Browse local and remote directories side by side. Filter, sort, rename, and drag across panes without losing your current selection.",
  },
  {
    title: "Transfers stay visible.",
    body: "Plan recursive uploads and downloads, watch pipelined throughput in real time, resolve file conflicts with full timestamps, and retry failures in place.",
  },
  {
    title: "Trust is an explicit decision.",
    body: "Unknown host keys prompt before connecting. Mismatched keys block immediately. Passwords and passphrases remain in macOS Keychain.",
  },
];

const principles = [
  {
    id: "keyboard",
    title: "Keyboard ready",
    body: "Fuzzy command palette search, predictable shortcuts, and pane focus navigation keep daily file work fast.",
  },
  {
    id: "contexts",
    title: "Multiple contexts",
    body: "Keep separate servers in tabs or open another window while global transfers remain observable.",
  },
  {
    id: "security",
    title: "Security by default",
    body: "OpenSSH-compatible host verification, Tailscale peer discovery, and Keychain credentials protect every session.",
  },
  {
    id: "transfers",
    title: "Transfer control",
    body: "Progress, conflicts, cancellation, and retries are explicit workspace states rather than silent background jobs.",
  },
];

const stack = [
  { name: "Rust", role: "Pure state machines and memory-safe systems core" },
  { name: "GPUI", role: "GPU-accelerated native macOS interface at 120 Hz" },
  { name: "russh", role: "Asynchronous SSH transport with 16 MiB pipelined streams" },
  { name: "Tokio", role: "Concurrent SFTP sessions, tree operations, and file watchers" },
  { name: "APFS", role: "Zero-copy clonefile acceleration for local transfers on macOS" },
];

function PrincipleIcon({ id }: { id: string }) {
  switch (id) {
    case "keyboard":
      return (
        <svg viewBox="0 0 20 20" fill="none" aria-hidden="true">
          <rect x="2.5" y="4.5" width="15" height="11" rx="2.5" stroke="currentColor" strokeWidth="1.5" />
          <path d="M6 8.5h1.5M9.25 8.5h1.5M12.5 8.5H14M6.5 12h7" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" />
        </svg>
      );
    case "contexts":
      return (
        <svg viewBox="0 0 20 20" fill="none" aria-hidden="true">
          <rect x="2.5" y="3.5" width="15" height="13" rx="2.5" stroke="currentColor" strokeWidth="1.5" />
          <path d="M10 3.5v13M2.5 7.5h15" stroke="currentColor" strokeWidth="1.5" />
        </svg>
      );
    case "security":
      return (
        <svg viewBox="0 0 20 20" fill="none" aria-hidden="true">
          <path d="M10 2.75L16 5.25V9.75C16 13.45 13.45 16.35 10 17.5C6.55 16.35 4 13.45 4 9.75V5.25L10 2.75Z" stroke="currentColor" strokeWidth="1.5" strokeLinejoin="round" />
          <path d="M7.5 10.25L9.25 12L12.75 8.25" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      );
    default:
      return (
        <svg viewBox="0 0 20 20" fill="none" aria-hidden="true">
          <path d="M6.5 15.5V4.5M6.5 4.5L3.75 7.25M6.5 4.5L9.25 7.25M13.5 4.5V15.5M13.5 15.5L10.75 12.75M13.5 15.5L16.25 12.75" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" />
        </svg>
      );
  }
}

const basePath = process.env.NEXT_PUBLIC_BASE_PATH || "";
const appIconSrc = `${basePath}/app-icon.png`;

export default function Home() {
  return (
    <main id="top">
      <Motion />

      <nav className="site-nav" aria-label="Primary navigation">
        <div className="site-nav-inner">
          <a className="brand" href="#top" aria-label="macSFTP home">
            <Image src={appIconSrc} alt="" width={32} height={32} priority unoptimized />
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
        </div>
      </nav>

      <div className="hero-surface">
        <header className="hero">
          <h1>Your files, across the wire.</h1>
          <p className="hero-copy">
            A focused SFTP client for macOS. Browse locally and remotely, move files with
            confidence, and keep every connection decision explicit.
          </p>
          <div className="hero-actions">
            <a className="primary-button" href="https://github.com/thenicealex/macSFTP/releases/latest">
              Download for macOS <span aria-hidden="true">↘</span>
            </a>
            <p className="release-note">Open source under MIT. Build from source on macOS.</p>
          </div>

          <section className="workspace-stage" id="workspace" aria-label="Interactive workspace preview">
            <AppPreview />
          </section>
        </header>
      </div>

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
              <h3>{capability.title}</h3>
              <p>{capability.body}</p>
            </article>
          ))}
        </div>
      </section>

      <section className="principles" id="principles">
        <div className="principles-inner">
          <div className="principles-copy" data-reveal>
            <h2>Native where it matters. Explicit where it counts.</h2>
            <p>
              Every interaction is engineered for predictable keyboard flow, observable transfer
              state, and direct macOS integration.
            </p>
          </div>
          <div className="principle-grid">
            {principles.map((item) => (
              <div className="principle-cell" key={item.title} data-reveal>
                <span className="principle-icon">
                  <PrincipleIcon id={item.id} />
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
            <Image src={appIconSrc} alt="" width={28} height={28} unoptimized />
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
