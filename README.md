# macSFTP showcase

Public product page for macSFTP, built with Vinext and deployed with OpenAI
Sites.

## Requirements

- Node.js 22.13 or newer

## Development

```bash
npm install
npm run dev
```

Before publishing, run:

```bash
npm test
npm run lint
npm audit --omit=dev
```

The site has no database, authentication, uploads, or runtime secrets. Product
claims and keyboard shortcuts must stay aligned with the macSFTP application.
