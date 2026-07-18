import type { Metadata } from "next";
import { Geist, Geist_Mono } from "next/font/google";
import { headers } from "next/headers";
import "./globals.css";

const geistSans = Geist({ variable: "--font-geist-sans", subsets: ["latin"] });
const geistMono = Geist_Mono({ variable: "--font-geist-mono", subsets: ["latin"] });

export async function generateMetadata(): Promise<Metadata> {
  const requestHeaders = await headers();
  const host = requestHeaders.get("x-forwarded-host") ?? requestHeaders.get("host") ?? "localhost:3000";
  const protocol = requestHeaders.get("x-forwarded-proto") ?? (host.startsWith("localhost") ? "http" : "https");
  const baseUrl = new URL(`${protocol}://${host}`);
  const socialImageUrl = new URL("/og.png", baseUrl).toString();

  return {
    metadataBase: baseUrl,
    title: "macSFTP — Your files, across the wire",
    description: "A focused, native macOS SFTP client built in Rust.",
    icons: { icon: "/app-icon.png", shortcut: "/app-icon.png" },
    openGraph: {
      title: "macSFTP — Your files, across the wire",
      description: "A focused, native macOS SFTP client built in Rust.",
      type: "website",
      images: [{ url: socialImageUrl, width: 1200, height: 630, alt: "macSFTP — Your files, across the wire" }],
    },
    twitter: {
      card: "summary_large_image",
      title: "macSFTP — Your files, across the wire",
      description: "A focused, native macOS SFTP client built in Rust.",
      images: [socialImageUrl],
    },
  };
}

export default function RootLayout({ children }: Readonly<{ children: React.ReactNode }>) {
  return (
    <html lang="en">
      <body className={`${geistSans.variable} ${geistMono.variable}`}>{children}</body>
    </html>
  );
}
