# llm-gateway: one OpenAI-style API (and a small chat page) in front of the
# local model servers: this PC's Ollama and, when the install adds one, a
# remote box such as an Orange Pi NPU server. Requests go to the backend that
# serves the requested model. No authentication, so it is opened only to the
# networks listed in `allowFrom` (default: nobody but this machine).
{ config, lib, pkgs, ... }:

let
  cfg = config.theos.llmGateway;
  backends = lib.optionalAttrs config.theos.localLlm {
    gpu = { base = "http://127.0.0.1:11434/v1"; models = [ "qwen3:8b" ]; };
  } // cfg.extraBackends;
in
{
  options.theos.llmGateway = {
    enable = lib.mkEnableOption "the local model gateway (OpenAI-style API + chat page)";
    port = lib.mkOption { type = lib.types.port; default = 8088; };
    allowFrom = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "192.168.1.0/24" ];
      description = "IPv4 networks allowed to reach the gateway's port. Empty: this machine only.";
    };
    extraBackends = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule {
        options = {
          base = lib.mkOption { type = lib.types.str; description = "Base URL of an OpenAI-style API, ending in /v1."; };
          models = lib.mkOption { type = lib.types.listOf lib.types.str; };
        };
      });
      default = { };
      description = "More backends (name -> base URL and model names), e.g. a board on the LAN.";
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.services.llm-gateway = {
      description = "Local model gateway (OpenAI-style API + chat page)";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      environment = {
        LLM_GATEWAY_LISTEN = "${if cfg.allowFrom == [ ] then "127.0.0.1" else "0.0.0.0"}:${toString cfg.port}";
        LLM_GATEWAY_BACKENDS = builtins.toJSON backends;
      };
      serviceConfig = {
        ExecStart = "${pkgs.python3}/bin/python3 ${../../../tools/llm-gateway}";
        DynamicUser = true;
        Restart = "on-failure";
        RestartSec = 5;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        MemoryMax = "256M";
      };
    };
    networking.firewall.extraCommands = lib.concatMapStrings (net: ''
      iptables -A nixos-fw -p tcp -s ${net} --dport ${toString cfg.port} -j nixos-fw-accept
    '') cfg.allowFrom;
  };
}
