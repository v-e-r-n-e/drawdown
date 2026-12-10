// Cloudflare Worker entry for the drawdown record board.
// Bindings (wrangler.jsonc): DB (D1), ASSETS (the fonts in ../src/fonts).
// Secrets: ADMIN_TOKEN (admin actions; off when unset), RATE_SALT (optional, mixed into rate-limit hashes).
import { createApp } from './src/app.js';

export default createApp();
