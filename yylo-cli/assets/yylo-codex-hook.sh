#!/bin/sh
# YYLO Codex SessionStart hook: atomically updates $YYLO_SCOPE_FILE (and $YYLO_REF_FILE)
# from stdin JSON without modifying Codex's user `notify` configuration.
set -eu
umask 077
LC_ALL=C
export LC_ALL

[ -n "${YYLO_SCOPE_FILE:-}" ] || [ -n "${YYLO_REF_FILE:-}" ] || exit 0

payload=$(cat 2>/dev/null || true)
[ -n "$payload" ] || exit 0

tmp=""
cleanup() {
  [ -n "${tmp:-}" ] && rm -f "$tmp" 2>/dev/null || true
}
trap cleanup EXIT

# Parse a top-level JSON string value for a given object key, tracking `{}` nesting depth
# and decoding JSON escapes (`\"`, `\\`, `\/`, `\t`, `\uXXXX`, and UTF-16 surrogate pairs)
# while stripping `\r`, `\n`, and NUL so pointer files remain strictly single-line safe.
extract_json_str() {
  printf '%s' "$1" | tr -d '\r\n' | awk -v target="$2" '
    function hexval(h, i, ch, v, p) {
      v = 0
      for (i = 1; i <= length(h); i++) {
        ch = substr(h, i, 1)
        p = index("0123456789abcdef", tolower(ch))
        if (p == 0) return -1
        v = v * 16 + (p - 1)
      }
      return v
    }
    function utf8_codepoint(cp, b1, b2, b3, b4) {
      # Strip NUL, CR, LF so pointer files cannot suffer line injection
      if (cp == 0 || cp == 10 || cp == 13) return ""
      if (cp < 128) return sprintf("%c", cp)
      if (cp < 2048) {
        b1 = 192 + int(cp / 64)
        b2 = 128 + (cp % 64)
        return sprintf("%c%c", b1, b2)
      }
      if (cp < 65536) {
        b1 = 224 + int(cp / 4096)
        b2 = 128 + (int(cp / 64) % 64)
        b3 = 128 + (cp % 64)
        return sprintf("%c%c%c", b1, b2, b3)
      }
      if (cp <= 1114111) {
        b1 = 240 + int(cp / 262144)
        b2 = 128 + (int(cp / 4096) % 64)
        b3 = 128 + (int(cp / 64) % 64)
        b4 = 128 + (cp % 64)
        return sprintf("%c%c%c%c", b1, b2, b3, b4)
      }
      return ""
    }
    function unescape_json(s, i, n, c, nxt, out, code, low, cp) {
      out = ""
      n = length(s)
      i = 1
      while (i <= n) {
        c = substr(s, i, 1)
        if (c == "\\") {
          if (i + 1 <= n) {
            nxt = substr(s, i + 1, 1)
            if (nxt == "\"" || nxt == "\\" || nxt == "/") {
              out = out nxt
              i += 2
              continue
            }
            if (nxt == "t") {
              out = out "\t"
              i += 2
              continue
            }
            if (nxt == "u" && i + 5 <= n) {
              code = hexval(substr(s, i + 2, 4))
              if (code >= 0) {
                i += 6
                if (code >= 55296 && code <= 56319 && i + 5 <= n && substr(s, i, 2) == "\\u") {
                  low = hexval(substr(s, i + 2, 4))
                  if (low >= 56320 && low <= 57343) {
                    cp = 65536 + (code - 55296) * 1024 + (low - 56320)
                    out = out utf8_codepoint(cp)
                    i += 6
                    continue
                  }
                }
                if (!(code >= 55296 && code <= 57343)) {
                  out = out utf8_codepoint(code)
                }
                continue
              }
            }
            i += 2
            continue
          }
          break
        }
        out = out c
        i += 1
      }
      return out
    }
    {
      s = $0
      n = length(s)
      i = 1
      depth = 0
      fallback = ""
      has_fallback = 0
      while (i <= n) {
        c = substr(s, i, 1)
        if (c == "{") {
          depth += 1
          i += 1
          continue
        }
        if (c == "}") {
          if (depth > 0) depth -= 1
          i += 1
          continue
        }
        if (c != "\"") {
          i += 1
          continue
        }
        # Read complete JSON string starting at i
        i += 1
        raw = ""
        while (i <= n) {
          ch = substr(s, i, 1)
          if (ch == "\\") {
            if (i + 1 <= n) {
              raw = raw substr(s, i, 2)
              i += 2
              continue
            }
            break
          }
          if (ch == "\"") {
            i += 1
            break
          }
          raw = raw ch
          i += 1
        }
        # Skip whitespace after string to check if it is an object key (followed by `:`)
        j = i
        while (j <= n && substr(s, j, 1) ~ /[ \t]/) j += 1
        if (j <= n && substr(s, j, 1) == ":") {
          k = unescape_json(raw)
          if (k == target) {
            j += 1
            while (j <= n && substr(s, j, 1) ~ /[ \t]/) j += 1
            if (j <= n && substr(s, j, 1) == "\"") {
              j += 1
              vraw = ""
              while (j <= n) {
                vc = substr(s, j, 1)
                if (vc == "\\") {
                  if (j + 1 <= n) {
                    vraw = vraw substr(s, j, 2)
                    j += 2
                    continue
                  }
                  break
                }
                if (vc == "\"") {
                  j += 1
                  break
                }
                vraw = vraw vc
                j += 1
              }
              val = unescape_json(vraw)
              if (depth == 1) {
                print val
                exit
              }
              if (!has_fallback) {
                fallback = val
                has_fallback = 1
              }
              i = j
              continue
            }
          }
        }
      }
      if (has_fallback) print fallback
    }
  '
}

sid=$(extract_json_str "$payload" "session_id")
tpath=$(extract_json_str "$payload" "transcript_path")
[ -n "$sid" ] || exit 0
now=$(date +%s)

update_ptr() {
  target="$1"
  [ -n "$target" ] || return 0
  dir=$(dirname "$target")
  base=$(basename "$target")
  mkdir -p "$dir"
  eff_path="$tpath"
  if [ -z "$eff_path" ] && [ -f "$target" ]; then
    eff_path=$(awk -F= '$1 == "session_path" { sub(/^[^=]*=/, ""); print; exit }' "$target" 2>/dev/null || true)
  fi
  tmp="${dir}/.tmp.${base}.$$"
  {
    printf 'harness=codex\n'
    printf 'session_id=%s\n' "$sid"
    printf 'session_path=%s\n' "$eff_path"
    if [ -f "$target" ]; then
      grep -v -E '^(harness|session_id|session_path|updated_at)=' "$target" 2>/dev/null || true
    fi
    printf 'updated_at=%s\n' "$now"
  } > "$tmp"
  chmod 600 "$tmp" 2>/dev/null || true
  mv -f "$tmp" "$target"
  tmp=""
}

update_ptr "${YYLO_SCOPE_FILE:-}"
update_ptr "${YYLO_REF_FILE:-}"
