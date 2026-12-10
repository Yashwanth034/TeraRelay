# TeraRelay Windows distribution and code signing

## Supported Windows installer

The supported Windows distribution format is the **per-user NSIS installer** (`*-setup.exe`). It uses the NSIS `currentUser` install mode. Its installer hook removes only the obsolete Explorer namespace registry entries left by older TeraRelay versions; it does not register a new Explorer Drive.

The WiX MSI remains excluded from Windows preview and public release builds. The current preview is NSIS-only; no Windows Explorer Drive registration is shipped.

## Internal Windows preview

The manual Desktop CI workflow creates an **unsigned, NSIS-only internal preview**. It intentionally has no release signing identity or updater artifacts. SmartScreen / Smart App Control warnings are expected for this artifact. The workflow verifies that the preview really is unsigned and adds a `WINDOWS-PREVIEW-ONLY.txt` notice to the artifact. Do not distribute that artifact to end users or advise users to disable Windows security.

## Public Windows release requirements

The release workflow admits Windows only when both conditions are true:

1. `WINDOWS_CERTIFICATE` and `WINDOWS_CERTIFICATE_PASSWORD` are configured as GitHub Actions secrets.
2. `WINDOWS_RELEASE_ACCEPTED` is set to the string `true` as a repository Actions variable **after** the Windows laptop acceptance plan has passed.

The certificate must be issued by a publicly trusted certificate authority for code signing, include its private key in the PFX, be currently valid, chain to a trusted root, and contain the Code Signing EKU (`1.3.6.1.5.5.7.3.3`). Self-signed certificates are not suitable for public distribution. Keep the same publisher identity for subsequent releases.

Create the PFX on a secure machine, protect it with a strong export password, and store only its base64 representation in `WINDOWS_CERTIFICATE`; store the export password in `WINDOWS_CERTIFICATE_PASSWORD`. Never commit the PFX, its password, private key, or thumbprint-bearing local certificate store export into the repository. The workflow imports the PFX into the ephemeral Windows runner, validates the certificate and trust chain, creates a temporary Tauri signing config, and deletes the temporary PFX file.

The Windows build uses SHA-256 Authenticode signatures and an RFC 3161 timestamp (`tsp: true`). The signing identity is applied to the TeraRelay executable, NSIS installer, and any bundled Remote Import helper that does not already have a valid Authenticode signature. The release verification step checks publisher identity and timestamp on TeraRelay's executable and installer, then checks trusted Authenticode signatures for all six bundled helper executables. It also fails if an MSI is produced.

The Windows release signing scripts are:

- `scripts/configure-windows-code-signing.ps1`
- `scripts/sign-windows-helpers.ps1`
- `scripts/verify-windows-release-signatures.ps1`

## SmartScreen expectations

A valid Authenticode signature identifies the publisher and protects the file's integrity; it does **not** guarantee that SmartScreen immediately stops displaying an unrecognized-app warning. SmartScreen also evaluates file and publisher reputation. Newly signed releases can still show a warning until reputation accumulates. EV certificates do not provide an instant SmartScreen bypass. Never promise users that signing alone guarantees a warning-free first launch.

For non-Store distribution, publish repeated releases with the same trusted signing identity and build reputation over time. Microsoft identifies Microsoft Store distribution as the path where the Store signs the app and avoids SmartScreen download warnings. See Microsoft's [SmartScreen reputation guidance](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/smartscreen-reputation) and [Authenticode timestamp guidance](https://learn.microsoft.com/en-us/windows/win32/seccrypto/time-stamping-authenticode-signatures).

## Native acceptance gate

Do not set `WINDOWS_RELEASE_ACCEPTED=true` until `WINDOWS_RELEASE_TEST_PLAN.md` has passed on the actual supported Windows laptop, including Telegram login/session restore, upload/download integrity, external player launching, Remote Import helpers, in-app folder operations, absence of the retired Explorer Drive UI, upgrades, and uninstall/reinstall cleanup. Windows-host CI compilation and installer signing do not replace those OS-level tests.

## Legacy Explorer Drive data preservation

The Windows Explorer Drive integration is retired. New builds do not connect to, project, or reconcile the old Cloud Files sync root, and the installer removes only the old Explorer namespace registry entries. It deliberately does **not** call `CfUnregisterSyncRoot` or delete `%USERPROFILE%/TeraRelay Drive`: Microsoft documents that unregistering can permanently remove dehydrated placeholders that may contain the only local copy of offline-only bytes. Existing users must keep that legacy folder untouched and manually copy out any files they need before considering separate cleanup. Normal in-app Telegram folders and metadata continue to work independently.
