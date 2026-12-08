# Gdrox Privacy Policy

**Effective date:** December 8, 2026

Gdrox is an open-source desktop app that syncs folders of your Google Drive with a folder on your computer. This policy explains what data Gdrox accesses, what it does with it, and what it never does.

**In short:** Gdrox runs entirely on your computer. It has no servers, no accounts of its own, no analytics, and no ads. Your files and your Google data go only between your computer and Google.

## 1. Data Gdrox accesses

When you sign in with Google, Gdrox asks for access to your Google Drive (`https://www.googleapis.com/auth/drive`) and receives:

- **Your Google account's basic identity:** email address and account ID, to show which account a profile belongs to and to make sure a sync folder is never mixed up between accounts.
- **Your Google Drive files and their metadata:** names, folders, sizes, modification times, checksums and revisions of the files and folders you choose to sync, and their content when downloading or uploading.

Gdrox needs full Drive access because it is a two-way sync app: it downloads files you select, uploads changes you make on your computer (only after you turn on Write Mode), and moves files you delete on your computer to the Google Drive trash.

## 2. How Gdrox uses this data

Gdrox uses your Google data **only** to provide its sync features to you:

- downloading the Drive folders you select to your computer and keeping them up to date;
- uploading local changes to Google Drive, when you have enabled Write Mode;
- showing sync status, conflicts, the activity journal and pending reviews in the app.

Gdrox does **not**:

- send your data to the developer or to any server other than Google's;
- sell, rent or share your data with anyone;
- use your data for advertising, profiling, or to train artificial intelligence or machine learning models;
- let any person read your data. The developer has no access to it.

### Google API Services User Data Policy

Gdrox's use and transfer to any other app of information received from Google APIs will adhere to the [Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy), including the Limited Use requirements.

## 3. Where your data is stored

Everything stays on your computer:

| Data | Where | How long |
|---|---|---|
| Google sign-in credentials (refresh token) | Your operating system's secure credential store (for example, the macOS Keychain), per profile | Until you remove the account or sign out |
| Synced files | The sync folder you choose | Until you delete them or exclude their folder |
| Sync database (file list, sync state, settings) | Gdrox's application data folder | Until you remove the account |
| Activity journal (what was synced, when) | Same database | 45 days |
| Files removed from your computer by sync | A Holding area inside your sync folder | 30 days, so you can restore them |
| Diagnostic logs | Gdrox's log folder | Until you delete them |

Communication with Google uses HTTPS (TLS).

## 4. Other connections

To check for updates, Gdrox downloads a signed update manifest from the project's GitHub releases (`github.com`). This request contains no personal or Google data. GitHub may log your IP address as described in the [GitHub Privacy Statement](https://docs.github.com/site-policy/privacy-policies/github-general-privacy-statement).

Gdrox makes no other network connections.

## 5. Your choices and deleting your data

- **Remove an account:** in Gdrox, open **Settings → Remove Account…**. This deletes the account's credentials, sync database and settings from your computer. Files in your sync folder and on Google Drive are not deleted.
- **Revoke access:** you can revoke Gdrox's access to your Google account at any time at [myaccount.google.com/permissions](https://myaccount.google.com/permissions).
- **Uninstall:** quit Gdrox, uninstall the app, and delete its application data and log folders. The [User Guide](user-guide.md) lists their location on each supported system.

Because the developer holds none of your data, there is nothing to request from or delete on the developer's side.

## 6. Children

Gdrox is not directed at children under 13 and does not knowingly collect data from them.

## 7. Changes to this policy

If this policy changes, the new version will be published at this address with a new effective date. Significant changes will be noted in the release notes.

## 8. Contact

Questions about this policy: open an issue at [github.com/egiraudy/Gdrox/issues](https://github.com/egiraudy/Gdrox/issues) or email **[CONTACT EMAIL]**.
