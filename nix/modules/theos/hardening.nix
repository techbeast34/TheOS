# Small, low-risk hardening from the 2026-12-02 security check. This is a
# desktop on a home LAN, not a router: it never needs to follow or send ICMP
# redirects, which only let another host on the LAN reroute its traffic.
# (Reverse-path filtering is already done by the NixOS firewall.)
{ lib, ... }:
{
  boot.kernel.sysctl = {
    "net.ipv4.conf.all.accept_redirects" = 0;
    "net.ipv4.conf.default.accept_redirects" = 0;
    "net.ipv6.conf.all.accept_redirects" = 0;
    "net.ipv6.conf.default.accept_redirects" = 0;
    "net.ipv4.conf.all.secure_redirects" = 0;
    "net.ipv4.conf.default.secure_redirects" = 0;
    "net.ipv4.conf.all.send_redirects" = 0;
    "net.ipv4.conf.default.send_redirects" = 0;
  };

  # No modem in this machine (mmcli: "No modems were found"); one less
  # root daemon listening on D-Bus.
  networking.modemmanager.enable = lib.mkForce false;
}
