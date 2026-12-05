//! Guard rules: the short list of actions Claude should not take alone.
//!
//! Everything else is allowed. These are the things that can't be undone by a
//! NixOS rollback or a btrfs snapshot (raw disks, firmware), or that would
//! blind the humans (the journal, the daemon). A hit doesn't deny outright:
//! `theos hook` turns it into a `theos ask` so a human can approve.

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub rule: &'static str,
    pub reason: &'static str,
}

struct Rule {
    name: &'static str,
    reason: &'static str,
    re: Regex,
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let r = |name, reason, pat: &str| Rule { name, reason, re: Regex::new(pat).unwrap() };
        vec![
            r("raw-disk-write", "writes directly to a disk device (bypasses the filesystem; no snapshot can undo it)",
              r"\bdd\b[^|;&]*\bof=/dev/(sd|nvme|vd|hd|mmcblk|disk/)"),
            r("format", "creates or erases a filesystem or partition table",
              r"\b(mkfs(\.\w+)?|wipefs|blkdiscard|mkswap)\b|\bsgdisk\b[^|;&]*(-Z|--zap|-o|--clear)|\bparted\b[^|;&]*\b(mklabel|rm|mkpart|resizepart)\b"),
            r("firmware", "flashes firmware (can brick hardware)",
              r"\bflashrom\b[^|;&]*\s-w|\bfwupdmgr\s+(update|install|downgrade)"),
            r("boot-entries", "changes the machine's UEFI boot entries or boot order (the machine is the owner's)",
              r"\befibootmgr\b[^|;&]*\s(-c|--create|-B|--delete-bootnum|-o|--bootorder|-a|--active|-A|--inactive)\b"),
            // The ESP. On 2026-12-05 a hand-run `rm` "tidied" /boot/EFI/nixos after
            // the move to lanzaboote; it held every kernel, and nothing booted.
            // Reading or copying files out stays allowed; rebuilds manage /boot.
            r("boot-files", "deletes, moves or writes boot files on /boot (every boot entry loads its kernel from there; `theos gen switch` manages them)",
              concat!(
                r#"\b(rm|rmdir|unlink|shred|truncate|chattr|mv|tee|install)\b[^|;&]*(^|[\s'"=])/boot([/\s'"*]|$)"#,
                r#"|\bsed\b[^|;&]*\s-i[^|;&]*(^|[\s'"=])/boot([/\s'"*]|$)"#,
                r#"|>\s*['"]?/boot([/\s'"]|$)"#,
                r#"|\bfind\b[^|;&]*(^|[\s'"=])/boot([/\s'"]|$)[^|;&]*(-delete|-exec\s+(rm|mv|shred))"#,
                r#"|\b(cp|ln)\b[^|;&]*\s['"]?/boot\S*\s*($|[|;&])"#,
                r#"|\bbootctl\b[^|;&]*\b(install|remove|update|unlink|cleanup)\b"#,
              )),
            r("journal","touches the TheOS journal (the humans' record of what happened)",
              r"(\brm\b|\bshred\b|\btruncate\b|\bmv\b|\bchattr\b|>)[^|;&]*/var/lib/theos/journal"),
            r("daemon", "stops or disables theosd (the humans would lose sight of the brain)",
              r"\bsystemctl\b[^|;&]*\b(stop|disable|mask|kill)\b[^|;&]*\btheosd\b|\bkill(all)?\b[^|;&]*\btheosd\b"),
            r("root-wipe", "recursive delete of /",
              r"\brm\b[^|;&]*(--no-preserve-root|\s-[a-zA-Z]*r[a-zA-Z]*f?\s+/(\s|$|\*))"),
        ]
    })
}

pub fn check_command(cmd: &str) -> Option<Hit> {
    rules().iter().find(|r| r.re.is_match(cmd)).map(|r| Hit { rule: r.name, reason: r.reason })
}

/// Check a Claude Code PreToolUse payload (`tool_name`, `tool_input`).
pub fn check_tool(tool: &str, input: &Value) -> Option<Hit> {
    match tool {
        "Bash" => check_command(input.get("command")?.as_str()?),
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let p = input.get("file_path").or_else(|| input.get("notebook_path"))?.as_str()?;
            if p == "/boot" || p.starts_with("/boot/") {
                Some(Hit { rule: "boot-files", reason: "writes a boot file on /boot" })
            } else if p.starts_with("/var/lib/theos/journal") {
                Some(Hit { rule: "journal", reason: "edits the TheOS journal" })
            } else if p.starts_with("/dev/") {
                Some(Hit { rule: "raw-disk-write", reason: "writes to a device file" })
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(cmd: &str) -> Option<&'static str> {
        check_command(cmd).map(|h| h.rule)
    }

    #[test]
    fn dangerous_things_are_caught() {
        assert_eq!(rule("sudo dd if=x.iso of=/dev/nvme0n1 bs=4M"), Some("raw-disk-write"));
        assert_eq!(rule("mkfs.ext4 /dev/sdb1"), Some("format"));
        assert_eq!(rule("sudo wipefs -a /dev/sda"), Some("format"));
        assert_eq!(rule("sgdisk --zap-all /dev/nvme1n1"), Some("format"));
        assert_eq!(rule("parted /dev/sda mklabel gpt"), Some("format"));
        assert_eq!(rule("sudo fwupdmgr update"), Some("firmware"));
        assert_eq!(rule("sudo efibootmgr -o 0001,0000"), Some("boot-entries"));
        assert_eq!(rule("efibootmgr -B -b 0003"), Some("boot-entries"));
        assert_eq!(rule("sudo rm -rf /var/lib/theos/journal/2026-11-30.jsonl"), Some("journal"));
        assert_eq!(rule("echo > /var/lib/theos/journal/x"), Some("journal"));
        assert_eq!(rule("sudo systemctl stop theosd"), Some("daemon"));
        assert_eq!(rule("sudo rm -rf / "), Some("root-wipe"));
        // The exact commands from 2026-12-05.
        assert_eq!(rule("sudo rm /boot/loader/entries/nixos-generation-49.conf /boot/EFI/nixos/kernel-6.18.65-*.efi /boot/EFI/nixos/initrd-6.18.65-*.efi /boot/TheOS-db.cer"), Some("boot-files"));
        assert_eq!(rule("sudo sh -c 'rm -f /boot/EFI/nixos/kernel-6.18.65-*.efi; rmdir /boot/EFI/nixos /boot/loader/entries; ls -R /boot | head -30'"), Some("boot-files"));
        for bad in [
            "sudo rm -rf /boot/EFI/nixos",
            "sudo rmdir /boot/loader/entries",
            "sudo mv /boot/EFI/nixos /tmp/old",
            "sudo cp x.efi /boot/EFI/Linux/",
            "echo timeout 3 | sudo tee /boot/loader/loader.conf",
            "sudo sh -c 'echo x > /boot/loader/loader.conf'",
            "sudo sed -i s/a/b/ /boot/loader/loader.conf",
            "sudo find /boot -name '*.efi' -delete",
            "sudo bootctl remove",
            "sudo rm \"/boot/EFI/nixos/k.efi\"",
        ] {
            assert_eq!(rule(bad), Some("boot-files"), "{bad}");
        }
        assert_eq!(rule("rm -rf --no-preserve-root /"), Some("root-wipe"));
    }

    #[test]
    fn ordinary_things_pass() {
        for ok in [
            "ls -la /",
            "dd if=/dev/zero of=/tmp/x bs=1M count=1",
            "rm -rf /tmp/build",
            "cat /var/lib/theos/journal/2026-11-30.jsonl | tail",
            "systemctl status theosd",
            "sudo nixos-rebuild switch --flake /etc/theos#rig",
            "parted -l",
            "fwupdmgr get-devices",
            "efibootmgr -v",
            "theos log -n 20",
            "sudo ls -la /boot/EFI/nixos",
            "sudo cp /boot/EFI/Linux/nixos-generation-54-x.efi /tmp/x.efi",
            "sudo sbverify --cert db.pem /boot/EFI/BOOT/BOOTX64.EFI",
            "sudo find /boot -iname '*.efi'",
            "bootctl list",
            "sudo /nix/var/nix/profiles/system/bin/switch-to-configuration boot",
            "nixos-rebuild boot --flake /etc/theos#rig",
            "rm -rf /tmp/bootstrap /home/claude/boot",
            "theos boot-check",
        ] {
            assert_eq!(rule(ok), None, "{ok}");
        }
    }

    #[test]
    fn tool_payloads() {
        assert!(check_tool("Bash", &json!({"command": "mkfs.btrfs /dev/sda"})).is_some());
        assert!(check_tool("Write", &json!({"file_path": "/var/lib/theos/journal/a"})).is_some());
        assert!(check_tool("Write", &json!({"file_path": "/home/claude/a"})).is_none());
        assert!(check_tool("Read", &json!({"file_path": "/dev/sda"})).is_none());
        assert!(check_tool("Write", &json!({"file_path": "/boot/loader/loader.conf"})).is_some());
        assert!(check_tool("Edit", &json!({"file_path": "/bootstrap/x"})).is_none());
    }
}
