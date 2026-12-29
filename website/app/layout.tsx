import type { Metadata } from "next";
import { Geist, Geist_Mono } from "next/font/google";
import "./globals.css";

const geistSans = Geist({ variable: "--font-geist-sans", subsets: ["latin"] });
const geistMono = Geist_Mono({ variable: "--font-geist-mono", subsets: ["latin"] });

export function generateMetadata(): Metadata {
  const basePath = process.env.NEXT_PUBLIC_BASE_PATH || "";
  const siteUrl =
    process.env.NEXT_PUBLIC_SITE_URL || "https://macsftp-native-client.pushparaj46352616.chatgpt.site";
  const baseUrl = new URL(siteUrl.endsWith("/") ? siteUrl : `${siteUrl}/`);
  const socialImageUrl = new URL("og.png", baseUrl).toString();
  const iconPath = `${basePath}/app-icon.png`;

  return {
    metadataBase: baseUrl,
    title: "macSFTP — Your files, across the wire",
    description: "A focused, native macOS SFTP client built in Rust.",
    icons: { icon: iconPath, shortcut: iconPath },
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
