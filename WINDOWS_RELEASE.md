# TeraRelay Windows distribution and code signing

## Supported Windows installer

The supported Windows distribution format is the **per-user NSIS installer** (`*-setup.exe`). It uses the NSIS `currentUser` install mode and the matching per-user Explorer namespace registration/unregistration hooks.

The WiX MSI is deliberately excluded from Windows preview and public release builds. The current Tauri WiX configuration does not expose a supported per-user install-scope setting, while TeraRelay's Explorer namespace and Cloud Files root are registered under `HKCU` and `%USERPROFILE%`. A machine-scoped MSI can therefore register Explorer state for the elevated installer account instead of the account that uses TeraRelay. Do not re-enable MSI distribution until a per-user WiX template and install/upgrade/uninstall tests are implemented. See the [Tauri WiX configuration](https://v2.tauri.app/reference/config/#wixconfig) and the [Tauri per-user MSI scope issue](https://github.com/tauri-apps/tauri/issues/13792).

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

Do not set `WINDOWS_RELEASE_ACCEPTED=true` until `WINDOWS_RELEASE_TEST_PLAN.md` has passed on the actual supported Windows laptop, including Telegram login/session restore, upload/download integrity, external player launching, Remote Import helpers, Explorer Cloud Files hydration and edits, offline reconciliation, upgrades, and uninstall/reinstall cleanup. Windows-host CI compilation and installer signing do not replace those OS-level tests.

## Uninstall and local placeholder behaviour

Windows Cloud Files unregister semantics are important: fully hydrated placeholders are reverted to ordinary local files, while dehydrated placeholders are removed from the local machine when the sync root is unregistered. This does not delete the Telegram-backed remote files; they are projected again when TeraRelay is reinstalled and signed in. The uninstaller must still refuse to detach a sync root it does not own or one that remains connected. Validate this with disposable files on the Windows acceptance machine before setting the public-release acceptance gate.
