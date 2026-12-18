#!/usr/bin/env bash
# Run on the build host and as the preamble of the reviewed, accelerated
# installer. Check before executing the candidate or changing any services.
# The pinned MORPS carry-less kernels also use SSE4.1 lane extracts, and the
# compiler enables SSSE3 and SSE3 (pni) with SSE4.1 for every crate.
if [[ $(uname -m) != x86_64 ]] || ! awk '
  /^processor[[:space:]]*:/ { processors++ }
  function has(flag) { return $0 ~ ("[[:space:]]" flag "([[:space:]]|$)") }
  /^flags[[:space:]]*:/ && has("pclmulqdq") && has("sse4_1") && has("ssse3") && has("pni") { supported++ }
  END { exit !(processors && supported == processors) }
' /proc/cpuinfo; then
  echo "This release requires x86-64 with PCLMULQDQ, SSE4.1, SSSE3 and SSE3 on every CPU. Build a portable release for this host." >&2
  exit 1
fi
