# tools/dev

Developer-only helpers that never ship in a release.

## local-daemon-e2e.ps1

Runs a throwaway khaen-daemon on this Windows machine and drives the closed-loop
calibration REST API against the fake measurement backend: no N150, no sound.

    cargo build -p khaen-daemon
    powershell -File tools/dev/local-daemon-e2e.ps1            # exit 0 = converged
    powershell -File tools/dev/local-daemon-e2e.ps1 -Keep      # keep the state dir

What it asserts: /healthz answers; auth setup + login work; a single_point_measure
job with target_spl_db=80 on channels [0,1] finishes succeeded with a terminal step;
level-search.json reports converged=true and the two channels end on different levels
(the fake backend has a fixed per-channel offset, so equal levels would mean the loop
ignored the channels).

Notes:

- Keep this file ASCII-only: Windows PowerShell 5.1 reads a .ps1 without a BOM as ANSI,
  and non-ASCII comments can swallow the next line and break parsing.
- JSON request bodies are written to files and sent with --data-binary @file; an inline
  -d argument loses its double quotes when PowerShell passes it to a native executable.
