# Build and Run Gdrox on Your Mac

This guide takes you from a fresh Mac to a working `Gdrox.app` that you built yourself. You don't need to be a developer. You will copy commands into the Terminal app and click through a few screens on Google's website and in Keychain Access.

Plan for about an hour the first time. Most of it is waiting for downloads and the first build.

**What you will do:**

1. [Check your Mac](#1-check-your-mac)
2. [Install the developer tools](#2-install-the-developer-tools)
3. [Get the Gdrox code](#3-get-the-gdrox-code)
4. [Create your own Google sign-in client](#4-create-your-own-google-sign-in-client)
5. [Create a code-signing certificate](#5-create-a-code-signing-certificate)
6. [Build Gdrox](#6-build-gdrox)
7. [Install and open Gdrox](#7-install-and-open-gdrox)
8. [Update to a newer version](#8-update-to-a-newer-version)
9. [Troubleshooting](#9-troubleshooting)

> [!NOTE]
> A build you make yourself is for your own use. The [Trademark Policy](https://github.com/gdrox-app/Gdrox/blob/main/TRADEMARKS.md) explains what you may and may not share under the Gdrox name.

---

## How to use the Terminal

Open **Terminal**: press `⌘ Space`, type `Terminal`, and press Return.

Each grey box below holds one command. Copy it, paste it into Terminal with `⌘ V`, and press Return. Wait until the command finishes and you see the prompt again (a line ending in `%`) before you paste the next one.

When a command asks for your password, type your Mac login password and press Return. Nothing appears while you type; that is normal.

---

## 1. Check your Mac

You need:

- **A Mac with Apple silicon or an Intel processor**, running **macOS 14 (Sonoma) or later.** Check both in  menu → **About This Mac**.
- **About 10 GB of free disk space** for the tools and the build, plus room for the files you will sync.
- **A Google account** whose Drive you want to sync.

---

## 2. Install the developer tools

Gdrox is written in two languages, Rust and Swift. You need the tools for both, plus `git` to download the code.

### 2.1 Apple's Command Line Tools (Swift and git)

```bash
xcode-select --install
```

A window opens. Click **Install**, accept the license, and wait for it to finish (5 to 20 minutes). If Terminal says the tools are *already installed*, skip ahead.

If you already have the full Xcode app, that works too.

### 2.2 Rust

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

When it asks how to proceed, press Return to choose the default installation. When it finishes, **quit Terminal (`⌘ Q`) and open it again** so it finds Rust.

Check that it worked:

```bash
rustc --version
```

You should see `rustc 1.100` or a higher number. If the number is lower, run `rustup update`.

---

## 3. Get the Gdrox code

This downloads the code into a folder named `Gdrox` in your home folder:

```bash
git clone https://github.com/gdrox-app/Gdrox.git ~/Gdrox
```

Then move into that folder. **Run this again every time you open a new Terminal window for the steps below:**

```bash
cd ~/Gdrox
```

---

## 4. Create your own Google sign-in client

Google only lets an app read your Drive if the app identifies itself with a *client ID*. Official Gdrox releases have one built in. A build you make yourself needs its own, which you create once in Google Cloud. It is free.

### 4.1 Create a project and turn on the Drive API

1. Go to [console.cloud.google.com](https://console.cloud.google.com) and sign in with your Google account. Accept the terms if asked.
2. Click the project picker at the top of the page, then **New project**. Name it `Gdrox` and click **Create**. Make sure the new project is selected in the picker.
3. Open the [Google Drive API page](https://console.cloud.google.com/apis/library/drive.googleapis.com) and click **Enable**.

### 4.2 Set up the sign-in screen

1. Open [Google Auth Platform](https://console.cloud.google.com/auth/overview) and click **Get started**.
2. **App information:** app name `Gdrox (my build)`, and your email as the support email. Click **Next**.
3. **Audience:** choose **External**. Click **Next**.
4. **Contact information:** your email. Click **Next**, agree to the policy, and click **Create**.
5. Go to **Audience** in the left menu. Under **Test users**, click **Add users**, enter the Google account whose Drive you will sync, and click **Save**.
6. Go to **Data Access** in the left menu. Click **Add or remove scopes**, paste `https://www.googleapis.com/auth/drive` into the box under **Manually add scopes**, click **Add to table**, then **Update** and **Save**.

### 4.3 Create the client

1. Go to **Clients** in the left menu and click **Create client**.
2. **Application type:** **Desktop app**. Name: `Gdrox`. Click **Create**.
3. A window shows the **Client ID** and **Client secret**. Leave it open for the next step. (You can come back to them later under **Clients**.)

### 4.4 Save the client in Gdrox's settings file

The build reads your client from a file named `.env.local` in the `Gdrox` folder. Git never uploads this file, so your client stays private.

Run these three commands one at a time. The first two each wait for you to paste a value and press Return:

```bash
read "id?Paste the Client ID, then press Return: "
```

```bash
read "secret?Paste the Client secret, then press Return: "
```

```bash
printf 'GDROX_OAUTH_CLIENT_ID=%s\nGDROX_OAUTH_CLIENT_SECRET=%s\n' "$id" "$secret" > ~/Gdrox/.env.local
```

Check the file:

```bash
cat ~/Gdrox/.env.local
```

You should see two lines: one starting with `GDROX_OAUTH_CLIENT_ID=` and ending in `.apps.googleusercontent.com`, and one starting with `GDROX_OAUTH_CLIENT_SECRET=GOCSPX-`.

> [!IMPORTANT]
> **Your Google sign-in lasts 7 days.** While the project is in Google's *Testing* mode, Google signs Gdrox out after 7 days and you have to sign in again. To stop that, go to **Audience** and click **Publish app**. Google then shows a "Google hasn't verified this app" warning when you sign in: click **Advanced**, then **Go to Gdrox (my build)**. That is expected for a client only you use. For maintainers, [OAuth Client Setup](oauth-setup.md) covers verification and branding.

---

## 5. Create a code-signing certificate

Gdrox keeps your Google sign-in in the macOS **Keychain**. macOS lets an app read its Keychain item only if the app's signature matches the one you approved. Without a certificate, every build gets a new signature, so after each rebuild macOS asks for your password again, and **Always Allow** never sticks.

A free certificate you create on your Mac fixes that. You do this once.

1. Open **Keychain Access**. On recent macOS it's hidden in favor of the Passwords app, so open it from Terminal:

   ```bash
   open -a "Keychain Access"
   ```

2. In the menu bar, choose **Keychain Access → Certificate Assistant → Create a Certificate…**
3. Fill in exactly:
   - **Name:** `Gdrox Local Signing` (the build looks for this exact name)
   - **Identity Type:** Self Signed Root
   - **Certificate Type:** Code Signing
   - Leave **Let me override defaults** unticked.
4. Click **Create**. When macOS warns that you are about to create a self-signed certificate, click **Continue**, then **Done**.

Check that the build will find it:

```bash
security find-identity -p codesigning | grep "Gdrox Local Signing"
```

You should see one line containing `"Gdrox Local Signing"`. It may end with `CSSMERR_TP_NOT_TRUSTED`; that is fine, because the certificate only has to be the same on every build, not trusted by other Macs. If you see nothing, check the name and try again.

This certificate only signs apps on your own Mac. It can't be used to publish apps, and it doesn't change how macOS trusts anything else.

---

## 6. Build Gdrox

```bash
cd ~/Gdrox
```

```bash
./scripts/build-macos-app.sh
```

The first build takes 5 to 15 minutes. Later builds are faster.

**During the build:**

- Near the start, check for the line `==> Loading OAuth client from .env.local`. If you see `warning: no GDROX_OAUTH_CLIENT_ID` instead, go back to [step 4.4](#44-save-the-client-in-gdroxs-settings-file).
- Near the end, check for the line `Signing … with local identity 'Gdrox Local Signing'`. If it says `Ad-hoc signing` instead, the build didn't find your certificate: go back to [step 5](#5-create-a-code-signing-certificate).
- The first time, macOS may ask whether `codesign` may use the key "Gdrox Local Signing". Enter your Mac password and click **Always Allow**.

At the end you'll see `==> Built …/dist/Gdrox.app`. You can ignore a warning about `update-manifest.json` being unsigned: that only matters for official releases.

---

## 7. Install and open Gdrox

Copy the app into your Applications folder and open it:

```bash
rm -rf /Applications/Gdrox.app && cp -R ~/Gdrox/dist/Gdrox.app /Applications/
```

```bash
open /Applications/Gdrox.app
```

The Gdrox icon appears in the menu bar at the top of the screen. Then:

1. **Add your account.** Follow [Adding a Google Drive Account](user-guide.md#2-adding-a-google-drive-account) in the User Guide. Your browser opens Google's sign-in page. Choose the account you added as a test user. If Google says the app isn't verified, click **Continue**, then allow access to Google Drive.
2. **Allow Keychain access once.** macOS asks whether `gdrox-agent` (or `gdrox`) may use the item `com.gdrox.profile.…` in your Keychain. Enter your Mac password and click **Always Allow**. Thanks to your certificate, you won't be asked again after a rebuild.
3. **Optional: start at login.** In Gdrox's **Settings** tab, under **macOS Login Item**, turn on **Start Gdrox Supervisor automatically at Login** so syncing runs in the background without the app open. macOS shows a "Background Items Added" notice. You can review it in System Settings → General → **Login Items & Extensions**.

> [!NOTE]
> Local builds don't include the Finder extension (the sync badges and right-click menu in Finder). It needs a separate Xcode target and isn't built by this script yet. Everything else works.

---

## 8. Update to a newer version

1. Get the latest code and build it:

   ```bash
   cd ~/Gdrox && git pull
   ```

   ```bash
   ./scripts/build-macos-app.sh
   ```

2. If **Start Gdrox Supervisor automatically at Login** is on, turn it off in Gdrox's Settings. This stops the background part still running the old version.
3. Quit Gdrox: menu bar icon → **Quit Gdrox**.
4. Install and open the new build:

   ```bash
   rm -rf /Applications/Gdrox.app && cp -R ~/Gdrox/dist/Gdrox.app /Applications/
   ```

   ```bash
   open /Applications/Gdrox.app
   ```

5. Turn **Start Gdrox Supervisor automatically at Login** back on if you use it.

Your accounts, folder choices and synced files are kept. They live outside the app.

---

## 9. Troubleshooting

| What you see | What to do |
| --- | --- |
| macOS asks for your Keychain password after every rebuild | The build didn't use your certificate: its output says `Ad-hoc signing`. Redo [step 5](#5-create-a-code-signing-certificate) with the exact name `Gdrox Local Signing`, rebuild, reinstall, and click **Always Allow** one last time. |
| `warning: no GDROX_OAUTH_CLIENT_ID` during the build, or sign-in fails at once in the app | `.env.local` is missing or in the wrong folder. Run `cat ~/Gdrox/.env.local`; if it doesn't show two lines, redo [step 4.4](#44-save-the-client-in-gdroxs-settings-file), then rebuild. |
| Google shows `Error 403: access_denied` | The account you chose isn't a test user. Add it under **Audience → Test users** ([step 4.2](#42-set-up-the-sign-in-screen)). |
| Google shows `Error 400: redirect_uri_mismatch` or `invalid_client` | The client isn't a **Desktop app**, or the ID was pasted incompletely. Create a Desktop app client ([step 4.3](#43-create-the-client)) and redo step 4.4. |
| Gdrox asks you to sign in again after a week | That's Google's 7-day limit in Testing mode. Sign in again, or publish the app ([step 4.4](#44-save-the-client-in-gdroxs-settings-file), last note). |
| `xcrun: error: invalid active developer path` | The Command Line Tools are missing. Redo [step 2.1](#21-apples-command-line-tools-swift-and-git). |
| `rustc … is not supported` or `requires rustc 1.100` | Your Rust is too old. Run `rustup update`, then build again. |
| `command not found: cargo` | Quit and reopen Terminal after installing Rust. If it persists, run `source "$HOME/.cargo/env"`. |
| Swift errors that mention the SDK or `swift-tools-version` | Update the Command Line Tools in System Settings → General → **Software Update**, then build again. |

Still stuck? [Open an issue](https://github.com/gdrox-app/Gdrox/issues) and paste the last 30 lines of the build output. Remove your client ID and secret first.

---

## For developers

To run the parts separately (`cargo run`, `swift run GdroxApp`), make faster debug builds (`BUILD_PROFILE=debug`), run the tests, or produce a signed and notarized release, see [Development, CLI & Release Workflow](development.md).
