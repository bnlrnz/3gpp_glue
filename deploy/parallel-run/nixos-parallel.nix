# Example NixOS host fragment for a side-by-side Glue variant.
#
# Import this from the host configuration alongside the legacy service modules.
# It deliberately uses separate state/runtime roots, loopback ports, per-role
# OS users/groups, and runtime secret files so every legacy path and port stays
# untouched during parallel-run comparison. Replace secret paths and adjust
# publicListeners/Caddy wiring for the deployment.
{ ... }:

{
  services.glue = {
    enable = true;
    stateDir = "/var/lib/glue-parallel";
    runtimeDir = "/run/glue-parallel";

    hub = {
      enable = true;
      user = "glue-parallel-hub";
      group = "glue-parallel-hub";
      auth.operatorTokenFile = "/run/secrets/glue-parallel-hub-token";
      publicListener = "127.0.0.1:18091";
      peers = {
        specs = "/run/glue-parallel/specs/internal.sock";
        scas = "/run/glue-parallel/scas/internal.sock";
        stats = "/run/glue-parallel/stats/internal.sock";
        sa3 = "/run/glue-parallel/sa3/internal.sock";
      };
      apps = [
        {
          name = "Specs (parallel)";
          url = "http://127.0.0.1:18092";
          healthUrl = "http://127.0.0.1:18092/healthz";
          category = "Specifications";
        }
        {
          name = "SCAS (parallel)";
          url = "http://127.0.0.1:18093";
          healthUrl = "http://127.0.0.1:18093/healthz";
          category = "SCAS";
        }
        {
          name = "SA3 (parallel)";
          url = "http://127.0.0.1:18094";
          healthUrl = "http://127.0.0.1:18094/health";
          category = "Meetings";
        }
      ];
      # Keep shared-state timers off while the legacy variant still owns daily
      # notifications; run `glue daily` manually during comparison.
      daily.enable = false;
    };

    specs = {
      enable = true;
      user = "glue-parallel-specs";
      group = "glue-parallel-specs";
      auth.operatorTokenFile = "/run/secrets/glue-parallel-specs-token";
      publicListener = "127.0.0.1:18092";
      sync.enable = false;
    };

    scas = {
      enable = true;
      user = "glue-parallel-scas";
      group = "glue-parallel-scas";
      auth.operatorTokenFile = "/run/secrets/glue-parallel-scas-token";
      publicListener = "127.0.0.1:18093";
    };

    stats = {
      enable = true;
      user = "glue-parallel-stats";
      group = "glue-parallel-stats";
      fetch.enable = false;
    };

    sa3 = {
      enable = true;
      user = "glue-parallel-sa3";
      group = "glue-parallel-sa3";
      auth.operatorTokenFile = "/run/secrets/glue-parallel-sa3-token";
      publicListener = "127.0.0.1:18094";
    };

    meetingsSupervisor = {
      enable = true;
      user = "glue-parallel-meetings";
      group = "glue-parallel-meetings";
      auth.operatorTokenFile = "/run/secrets/glue-parallel-supervisor-token";
      publicListener = "127.0.0.1:18095";
      # Avoid automatic mailbox scans while comparing; trigger scans via the
      # Hub /mail page or `/internal/v1/meetings/mail/scan` explicitly.
      mailScan.enable = false;
    };
  };
}
