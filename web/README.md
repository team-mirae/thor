# thor web UI

The browser UI for thord. It uses React, TypeScript, and Vite, with plain CSS. It talks only to the HTTP API in [`../docs/api.md`](../docs/api.md).

## Develop

```sh
pnpm install
pnpm dev          # http://localhost:5173
```

The dev server proxies `/api`, `/healthz` and `/readyz` to thord at `http://127.0.0.1:7420`, so start thord first.

## Check

```sh
pnpm typecheck    # tsc --noEmit
pnpm test         # vitest: feed reducer, formatting, markdown, permission keys
pnpm build        # writes dist/
```

## How thord serves it

`pnpm build` writes a static bundle to `web/dist`. thord serves that directory at `/` and the API under `/api` on `http://127.0.0.1:7420`. Client routes are `/sessions`, `/sessions/:id`, `/endpoints`, `/permissions` and `/settings`, so for any non-API path that is not a file in `dist`, thord must serve `dist/index.html` (an SPA fallback).

Live session updates use the SSE stream `GET /api/sessions/:id/events?after=N`. The UI reconnects with the last seq it saw. Settings (theme, language, send key, default endpoint) are kept in this browser's `localStorage` only.
