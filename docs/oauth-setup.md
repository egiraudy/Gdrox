# Gdrox OAuth Configuration (Maintainer / Build Setup)

End users sign in to Gdrox through a **one-click browser callout** (`gdrox auth login` or "Sign in with Google" in the app) and **never visit Google Cloud Console**.

Because Google Drive API v3 requires an OAuth 2.0 `client_id` on every authorization request, Gdrox uses an **app-owned Desktop OAuth Client ID** injected at **build time** (kept out of source control so credentials are never committed to a public repo).

## One-Time Setup for Maintainer / Local Builds

Building for yourself? [Build and Run Gdrox on Your Mac](build-from-source.md#4-create-your-own-google-sign-in-client) walks through these steps screen by screen.

1. Create a Google Cloud Project (e.g., `gdrox-app`) and enable **Google Drive API**.
2. Configure **Google Auth Platform → Branding / Audience** with scope `https://www.googleapis.com/auth/drive`.
3. Create **one** Desktop OAuth Client (**Clients → Create Client → Desktop app**).
4. Put the credentials in a git-ignored `.env.local` file at the repo root (or pass them as build-time CI secrets for signed releases):
   ```bash
   GDROX_OAUTH_CLIENT_ID="1234567890-xxxx.apps.googleusercontent.com"
   GDROX_OAUTH_CLIENT_SECRET="GOCSPX-xxxxxxxxxxxx"
   ```
5. Build & run — Gdrox opens the browser immediately with zero prompts:
   ```bash
   cargo run -p gdrox-cli -- auth login --profile personal
   ```

## Consent Screen Branding (Google Auth Platform → Branding)

- **App logo:** [`docs/branding/gdrox-logo-120.png`](branding/gdrox-logo-120.png) (120×120 PNG, made from the app icon). Uploading a logo means Google must verify the branding before it shows.
- **App home page, privacy policy, terms of service:** must be public URLs on an **authorized domain** you have verified in Google Search Console. Gdrox uses `gdrox.app`: verify it with an account that owns or edits the Google Cloud project, then add it under Authorized domains:
  - Home page: `https://gdrox.app/`
  - Privacy policy: `https://gdrox.app/privacy-policy`
  - Terms of service: `https://gdrox.app/terms-of-service`
- **Hosting:** GitHub Pages serves these pages from `docs/` on `main` (Settings → Pages). `docs/CNAME` sets the domain, so keep that file: without it the site goes back to `https://gdrox-app.github.io/Gdrox/`. Check that the three addresses above open before you submit for verification.
- The privacy policy must keep the Google API Services User Data Policy / Limited Use statement and describe exactly what the app does with Drive data; update it if the app's data handling changes.

## Notes for Public Release (> 100 Users)

- **Testing mode:** Up to 100 listed test users; Google expires refresh tokens after **7 days**.
- **Unverified Production:** Move out of Testing so refresh tokens don't expire after 7 days. Up to 100 external users can sign in (with Google's unverified-app click-through).
- **Public distribution (> 100 users):** Because `https://www.googleapis.com/auth/drive` is a Google **restricted scope**, scaling an app-owned client beyond 100 external users requires Google's [Restricted Scope OAuth Verification](https://developers.google.com/identity/protocols/oauth2/production-readiness/restricted-scope-verification) and an annual CASA Tier 2 security assessment, plus monitoring the shared 1,000,000 units/min per-project quota.
- **Self-builders / Power users:** Anyone building from source without `.env.local` can still pass `--client-id` / `--client-secret` (or `GDROX_CLIENT_ID` / `GDROX_CLIENT_SECRET`) to use their own project quota.
