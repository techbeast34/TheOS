# OVMF for the Windows VM: Secure Boot with the Microsoft keys enrolled
# (Windows 11 wants it), and, when `vendor` is set, the firmware vendor string
# the guest reads from the UEFI system table replaced with the host's, so the
# guest's firmware does not announce "EDK II".
{ OVMF, lib, vendor ? null }:

(OVMF.override {
  secureBoot = true;
  msVarsTemplate = true;
  # The guest's TPM (passed through) needs the firmware's TPM 2.0 support:
  # measured boot, and BitLocker/Windows 11 see it from the firmware on.
  tpmSupport = true;
}).overrideAttrs (old: {
  pname = "OVMF-stealth";
  postPatch = (old.postPatch or "") + lib.optionalString (vendor != null) ''
    # PcdFirmwareVendor is a fixed-at-build string PCD; set it for every platform
    # description and package declaration that names it.
    echo ${lib.escapeShellArg vendor} | grep -q '^[A-Za-z0-9 ,._()-]*$' || { echo "firmware vendor has unsupported characters"; exit 1; }
    files=$(grep -rl 'PcdFirmwareVendor' MdeModulePkg/MdeModulePkg.dec OvmfPkg/*.dsc OvmfPkg/*.dsc.inc 2>/dev/null || true)
    echo "PcdFirmwareVendor patched in: $files"
    for f in $files; do
      sed -i -E 's#(gEfiMdeModulePkgTokenSpaceGuid\.PcdFirmwareVendor\|)L"[^"]*"#\1L"${vendor}"#' "$f"
    done
    grep -rn 'PcdFirmwareVendor' MdeModulePkg/MdeModulePkg.dec OvmfPkg/*.dsc OvmfPkg/*.dsc.inc 2>/dev/null || true
  '';
})
