#!/usr/bin/env bash
# Run the no-paid-API evals inside ferrosa-oss-eval and copy the summary back.
#
#   vm/oss/run-evals.sh            # sizes: see guest/run-evals.sh
#   BRIGHT_MAX_DOCS=2000 vm/oss/run-evals.sh
#
# Reports stay in the guest under /var/lib/ferrosa-oss-eval/evals/runs/<stamp>/;
# the summary lands in vm/oss/results/<stamp>.md (gitignored scratch) for a
# human to fold into RESULTS.md.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VM=ferrosa-oss-eval
knobs=()
for k in BRIGHT_SPLITS BRIGHT_MAX_DOCS BRIGHT_EXAMPLES MEMORYBENCH_CASES FUSION_PROFILES MCP_BATCH MEMORYBENCH_BATCH SKIP_DOWNLOAD; do
    if [[ -n "${!k:-}" ]]; then knobs+=("$k=${!k}"); fi
done
run_dir=$(limactl shell --workdir / "$VM" -- env ${knobs[@]+"${knobs[@]}"} bash /src/exports/current/vm/oss/guest/run-evals.sh \
    | tee /dev/stderr | tail -n 1)
[[ "$run_dir" == /var/lib/ferrosa-oss-eval/evals/runs/* ]] || { echo "[run-evals] FAILED: no run directory reported" >&2; exit 1; }
mkdir -p "$HERE/results"
limactl copy "$VM:$run_dir/summary.md" "$HERE/results/$(basename "$run_dir").md"
echo "[run-evals] summary: $HERE/results/$(basename "$run_dir").md"
