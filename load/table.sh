#!/usr/bin/env bash
# Prints a run's summary.json as a table. A ramp run: one row per VU level, with
# measured request counts,
# p50, p95, p99, the share of failed requests and whether the level's
# thresholds held. A steady run: one row per request name.
#   load/table.sh summary.json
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
