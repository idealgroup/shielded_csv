#!/usr/bin/env bash
# Prints a run's summary.json as a table. A ramp run: one row per VU level, with
# measured request counts,
# p50, p95, p99, the share of failed requests and whether the level's
# thresholds held. A steady run: one row per request name.
#   load/table.sh summary.json
# A spike run (load/spike.js): one column per level, one row per route's p95
# (the canary's p99), then the level's failures (service requests only when
# the run tagged them, with fixture-helper failures in a row of their own),
# outcomes and bytes; MB/s over the level's length: the run's step_secs, as
# the script recorded it, else STEP_SECS (default 20). A tabs run
# (load/tabs.js): one row per level, with the lists a second served without
# failing over that length, and the iterations k6 dropped.
if jq -e '.metrics | keys | any(startswith("http_req_duration{level:"))' "$1" >/dev/null; then
  jq -r --argjson step "${STEP_SECS:-20}" '.metrics as $m
    | ($m.step_secs.value // $step) as $step
    | [$m | keys[] | select(startswith("http_req_duration{level:")) | capture("level:(?<l>[0-9]+)").l | tonumber] | unique as $levels
    | [$m | keys[] | select(startswith("http_req_duration{level:")) | capture("name:(?<n>[^}]+)").n] | unique as $routes
    |
      def cell: if . == null then "-" else (. * 10 | round / 10 | tostring) end;
      (["level"] + ($levels | map(tostring))),
      ($routes[] as $r | [if ($r | startswith("health")) then "\($r) p99" else "\($r) p95" end]
        + ($levels | map($m["http_req_duration{level:\(.),name:\($r)}"] | if . == null then "-" else (if ($r | startswith("health")) then .["p(99)"] else .["p(95)"] end | cell) end))),
      # Service requests only when the run tagged them (fixture requests
      # apart); older summaries have only the aggregate of the level.
      (["failed %"] + ($levels | map(($m["http_req_failed{level:\(.),target:service}"] // $m["http_req_failed{level:\(.)}"]).value * 10000 | round / 100 | tostring))),
      (["fixture failed %"] + ($levels | map($m["http_req_failed{level:\(.),target:fixture}"].value | if . == null then "-" else (. * 10000 | round / 100 | tostring) end))),
      (["thresholds"] + ($levels | map(. as $l | [$m | to_entries[] | select(.key | test("[{,]level:\($l)[,}]") or endswith("{scenario:canary\($l)}")) | .value.thresholds // {} | to_entries[] | .value] | if any then "over" else "ok" end))),
      (["wallets"] + ($levels | map($m["iterations{scenario:wallets\(.)}"].count // 0 | tostring))),
      (["dropped iterations"] + ($levels | map(. as $l | [$m | to_entries[] | select(.key | test("^dropped_iterations\\{scenario:[a-z]+\($l)\\}$")) | "\(.key | capture("scenario:(?<s>[a-z]+)").s) \(.value.count)" | select(endswith(" 0") | not)] | if length == 0 then "0" else join(", ") end))),
      (["create: welcome queued (all)"] + ($levels | map($m["welcomes_accepted{level:\(.)}"].count // 0 | tostring))),
      (["create: challenge"] + ($levels | map($m["create_challenge{level:\(.)}"].count // 0 | tostring))),
      (["create: challenge p95 ms"] + ($levels | map($m["create_challenge_ms{level:\(.)}"]["p(95)"] // null | cell))),
      (["create: queued once solved"] + ($levels | map($m["welcomes_solved{level:\(.)}"].count // 0 | tostring))),
      (["create: admitted p95 s"] + ($levels | map($m["create_admit_s{level:\(.)}"]["p(95)"] // null | cell))),
      (["create: busy 429"] + ($levels | map($m["create_busy{level:\(.)}"].count // 0 | tostring))),
      (["create: gave up busy"] + ($levels | map($m["create_gave_up{level:\(.)}"].count // 0 | tostring))),
      (["create: unsolved"] + ($levels | map($m["create_unsolved{level:\(.)}"].count // 0 | tostring))),
      # Runs before create_failed counted every `welcome: false` and
      # unexpected status as refused.
      (["create: refused \(if ($m | keys | any(startswith("create_failed"))) then "full" else "(all)" end)"] + ($levels | map($m["create_refused{level:\(.)}"].count // 0 | tostring))),
      (["create: failed"] + ($levels | map($m["create_failed{level:\(.)}"].count // "-" | tostring))),
      (["checks failed"] + ($levels | map($m["checks{level:\(.)}"].fails // "-" | tostring))),
      (["receipts unverified"] + ($levels | map($m["receipts_unverified{level:\(.)}"].count // "-" | tostring))),
      (["fixtures outstanding"] + ($levels | map($m["fixtures_outstanding{level:\(.)}"].count // "-" | tostring))),
      (["proofs delivered / full"] + ($levels | map("\($m["proofs_delivered{level:\(.)}"].count // 0) / \($m["proofs_full{level:\(.)}"].count // 0)"))),
      (["backups skipped"] + ($levels | map($m["backups_skipped{level:\(.)}"].count // 0 | tostring))),
      (["backups full (507)"] + ($levels | map($m["backups_full{level:\(.)}"].count // 0 | tostring))),
      (["KB per wallet"] + ($levels | map(($m["data_received{scenario:wallets\(.)}"].count // 0) / ([$m["iterations{scenario:wallets\(.)}"].count // 0, 1] | max) / 1000 | round | tostring))),
      (["wallets MB/s"] + ($levels | map(($m["data_received{scenario:wallets\(.)}"].count // 0) / $step / 1e6 | cell))),
      (["all MB/s"] + ($levels | map(($m["data_received{level:\(.)}"].count // 0) / $step / 1e6 | cell)))
    | @tsv' "$1" | column -t -s$'\t'
  exit
fi
if jq -e '.metrics | keys | any(startswith("http_req_duration{scenario:tabs"))' "$1" >/dev/null; then
  { printf 'tabs\trequests\tserved_per_s\tp50_ms\tp95_ms\tp99_ms\tfailed_pct\tdropped\tthresholds\n'
  jq -r --argjson step "${STEP_SECS:-20}" '.metrics as $m
    | ($m.step_secs.value // $step) as $step
    | ($m | keys[] | select(startswith("http_req_duration{scenario:tabs")) | capture("scenario:tabs(?<s>[0-9]+)").s | tonumber) as $v
    | $m["http_req_duration{scenario:tabs\($v)}"] as $d
    | $m["http_req_failed{scenario:tabs\($v)}"] as $f
    | $m["http_reqs{scenario:tabs\($v)}"] as $r
    | $m["dropped_iterations{scenario:tabs\($v)}"] as $x
    | [$v, ($r.count // 0), (($r.count // 0) * (1 - ($f.value // 0)) / $step | round), ($d.med * 100 | round / 100), ($d["p(95)"] * 100 | round / 100),
       ($d["p(99)"] * 100 | round / 100), (($f.value // 0) * 10000 | round / 100), ($x.count // 0),
       (if ([$d, $f, $x] | map(.thresholds // {} | to_entries[] | .value) | any) then "over" else "ok" end)] | @tsv' "$1" | sort -n; } | column -t -s$'\t'
  exit
fi
# The header is printed apart from the rows: BSD column (macOS) has no -N.
{ jq -r 'if (.metrics | keys | any(startswith("http_req_duration{scenario:vus"))) then "vus,requests,p50_ms,p95_ms,p99_ms,failed_pct,thresholds" else "route,p50_ms,p95_ms,p99_ms,max_ms" end | gsub(","; "\t")' "$1"
jq -r '.metrics as $m
  | if ($m | keys | any(startswith("http_req_duration{scenario:vus"))) then
      ($m | keys[] | select(startswith("http_req_duration{scenario:vus")) | capture("scenario:vus(?<s>[0-9]+)").s | tonumber) as $v
      | $m["http_req_duration{scenario:vus\($v)}"] as $d
      | $m["http_req_failed{scenario:vus\($v)}"] as $f
      | $m["http_reqs{scenario:vus\($v)}"] as $r
      | [$v, ($r.count // "n/a"), ($d.med * 100 | round / 100), ($d["p(95)"] * 100 | round / 100),
         ($d["p(99)"] * 100 | round / 100), ($f.value * 10000 | round / 100),
         (if ([$d.thresholds[], $f.thresholds[]] | any) then "over" else "ok" end)] | @tsv
    else
      ($m | keys[] | select(startswith("http_req_duration{name:")) | capture("name:(?<n>[^}]+)").n) as $n
      | $m["http_req_duration{name:\($n)}"] as $d
      | [$n, ($d.med * 100 | round / 100), ($d["p(95)"] * 100 | round / 100), ($d["p(99)"] * 100 | round / 100),
         ($d.max * 100 | round / 100)] | @tsv
    end' "$1" | sort -n; } | column -t -s$'\t'
jq -r '.metrics | "total \(.http_reqs.count) requests, \(.http_reqs.rate | round)/s, failed \((.http_req_failed.value // 0) * 100 | round)%"' "$1"
