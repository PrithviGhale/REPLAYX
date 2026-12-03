# Stable releases require timestamped Authenticode on the installer, the app
# and the worker. Two one-time exceptions exist. Each needs an explicit opt-in
# and accepts only the approved bytes of its one version:
#   -AllowUnsigned040  REPLAYX 0.4.0
#   -AllowUnsigned041  REPLAYX 0.4.1, the NVIDIA compatibility patch. The owner
#                      approved it on December 3, 2026: no code-signing
#                      identity was available without payment or enrollment.
# Every other version, and every build without an opt-in, still requires
# timestamped Authenticode. In-app updates always require the Tauri signature.
function Assert-ReleaseAuthenticode {
    param(
        [Parameter(Mandatory)][string]$Path,
        [Parameter(Mandatory)][string]$Version,
        [Parameter(Mandatory)][ValidateSet('Installer','App','Worker')][string]$Role,
        [switch]$AllowUnsigned040,
        [switch]$AllowUnsigned041
    )
    if ($AllowUnsigned040 -and $AllowUnsigned041) { throw 'Choose at most one unsigned exception.' }
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($AllowUnsigned040) {
        # The pinned unsigned 0.4.0 builds are the qualified fallback, the
        # redesigned candidate and the final runtime discovery build (1d3ca8d).
        # Each role must match a pinned file byte for byte. App
        # hashes are of the file packed in the installer, which carries Tauri's
        # NSIS bundle marker (target/release keeps the unmarked build).
        $approved = @{
            Installer = @('0F2E944EFAEA6C2106D4FF91BDAA05BE63019CF6C34E63BF03AF9E46FEE53576',
                          'AAEA05CAC9169FD025F895AE62A21A5EFE652E4562CEFA9DC0E2DFC0DBFD3169',
                          '6C12440532AF60E99ED683CDF8D15E51E33D73CD5EB126BE7F3F52BEC6C52D05')
            App = @('341349C4C2A5A8DC5CF3F4D39A0004236397629145C6E7F9C240594BB75E18F5',
                    'D40ECC03AED5A130D4CBFA99BB728799DAD1C9C3BA3E1E1F789867FAB7084684',
                    '3A4DDA0FFE9D58ECE69109203576C81459FA55F9980A42E67818D93E1603C6BA')
            Worker = @('F49064F886AE99FDFE3D8A76D733583BE153BCCD3FFA68D1941A65419A0DFE5F',
                       '9636C8991764A1931A02B0753B81B03E2772A1DB859482E8CC990CDF547738EC',
                       'AEE1CAF52BCAEA1287590F8322B018790E2EE1DEA48770FE27564ACEC949C3A7')
        }
        if ($Version -cne '0.4.0' -or $signature.Status -ne 'NotSigned' -or
            (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -cnotin $approved[$Role]) {
            throw "The unsigned exception only covers the approved 0.4.0 $Role bytes."
        }
        return
    }
    if ($AllowUnsigned041) {
        # Exactly one build: the qualified 0.4.1 installer, plus the app (as
        # packed, with Tauri's NSIS marker) and the worker that it installs.
        $approved = @{
            Installer = @('03DB9E25BA9E6AE8F4203E7FE067E7BB66FCF94592972C7D3FB456AF091F8923')
            App = @('87C53BB42CFFF1DEB546B52CC109BA6A552C3D44F1A6DB553B3EFA7782574719')
            Worker = @('906F909CB59236EB7C1A28A89C6F5A8E7FB8828A3E52FD6A38BCD1DFD35E468E')
        }
        if ($Version -cne '0.4.1' -or $signature.Status -ne 'NotSigned' -or
            (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -cnotin $approved[$Role]) {
            throw "The unsigned exception only covers the approved 0.4.1 $Role bytes."
        }
        return
    }
    if ($signature.Status -ne 'Valid' -or !$signature.TimeStamperCertificate) {
        throw "Expected a valid timestamped Authenticode signature on $Path. Got $($signature.Status)."
    }
}
