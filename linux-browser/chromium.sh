#!/usr/bin/env bash
# Linux で拡張 (extension/) を headless Chromium に載せて常駐させる (#62)。拡張はここでだけ動かす。
# systemd --user の gh-actions-browser.service から起動する。手で試すなら ./chromium.sh
#
# - snap の Chromium を使う (Playwright 同梱の Chromium は sandbox が使えず落ちる)。
#   snap は $HOME 直下の隠しディレクトリを読めないので、プロファイルは ~/snap/chromium/common/ に置く
# - CDP は 127.0.0.1:9223 だけ。github-login.sh / github-logout.mjs がここに繋ぐ。外には出さない
# - 起動後に developer-mode.mjs でデベロッパー モードをオンにする (オフだと reload で拡張が無効化される)
# - User-Agent から HeadlessChrome を外す (GitHub のログイン画面で弾かれないように)
# - ダッシュボード (bridge に繋ぐ本体) は起動後に CDP の /json/new で開く。起動時の URL に渡すと、
#   拡張の読み込みより先に開いてタブの中身が空のまま bridge に繋がらない。headless は起動時の URL を
#   1 つしか受けない (2 つ渡すと "Multiple targets are not supported in headless mode" で status 13)。
#   前回のタブが復元されていたら閉じてから開く (ダッシュボードが 2 枚だと bridge に 2 つ繋がる)。
#   github.com のタブ (alive の購読) は background が自分で開く
# - 起動後は bridge を 1 分ごとに見る (#89)。bridge は応答しているのに拡張 (ダッシュボード = extension@) が
#   MISS_LIMIT 回続けて居なければ、Chromium を止めて終わる → systemd (Restart=always) が起動し直す。
#   Chromium が生きたまま拡張だけ外れると、落ちていないので Restart が効かない (2026-12-09)。
#   bridge が落ちているあいだは数えない (bridge は止めない・触らない)。
#   Chromium は snap の scope (snap.chromium.*.scope) に移るので systemctl status には bash しか出ないが、
#   $PID は Chromium 本体で、落ちれば下の見張りが抜けてこのスクリプトも終わる
set -euo pipefail
DIR="$(dirname "$(readlink -f "$0")")"
EXT="$(cd "$DIR/../extension" && pwd)"
PROFILE="${GH_ACTIONS_BROWSER_PROFILE:-$HOME/snap/chromium/common/gh-actions-live-profile}"
CHROMIUM="${GH_ACTIONS_BROWSER_CHROMIUM:-/snap/bin/chromium}"
BRIDGE="${GH_ACTIONS_BRIDGE_URL:-http://127.0.0.1:8799}"
MISS_LIMIT="${GH_ACTIONS_BROWSER_MISS_LIMIT:-5}"   # 分
EXT_ID=oaadakmclelmnaieokjbhldfacfckaaj   # manifest.json の key から決まる (key を変えるとずれる)

mkdir -p "$PROFILE"
chmod 700 "$PROFILE"
"$CHROMIUM" \
  --headless=new \
  --user-data-dir="$PROFILE" \
  --password-store=basic \
  --user-agent="Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36" \
  --remote-debugging-address=127.0.0.1 \
  --remote-debugging-port=9223 \
  --disable-extensions-except="$EXT" \
  --load-extension="$EXT" \
  about:blank &
PID=$!
trap 'kill "$PID" "${NAP:-}" 2>/dev/null' TERM INT

CDP=http://127.0.0.1:9223
for _ in $(seq 60); do curl -sf "$CDP/json/version" >/dev/null && break; sleep 1; done
sleep 3   # 拡張 (service worker) の読み込みを待つ
# デベロッパー モードをオンにする。オフのままだと chrome.runtime.reload() (ダッシュボードの「再読込」/ bridge の
# reload) で拡張が UNPACKED として入り直し、unsupported developer extension で無効化されて戻らない
node "$DIR/developer-mode.mjs" || true
DASH="chrome-extension://$EXT_ID/dashboard.html"
for id in $(curl -sf "$CDP/json/list" | grep -o '"id": *"[^"]*"\|"url": *"[^"]*"' | paste - - | grep -F "$DASH" | sed 's/.*"id": *"\([^"]*\)".*/\1/'); do
  curl -sf "$CDP/json/close/$id" >/dev/null || true
done
curl -sf -X PUT "$CDP/json/new?$DASH" >/dev/null || echo "[gh-actions-browser] ダッシュボードを開けなかった" >&2
miss=0
while kill -0 "$PID" 2>/dev/null; do
  sleep 60 & NAP=$!
  wait "$NAP" || true
  kill -0 "$PID" 2>/dev/null || break
  clients="$(curl -fsS --max-time 5 "$BRIDGE/" 2>/dev/null)" || { miss=0; continue; }   # bridge が居ない: 数えない
  if grep -q '"extension@' <<<"$clients"; then miss=0; continue; fi
  miss=$((miss + 1))
  echo "[gh-actions-browser] 拡張が bridge に居ない ($miss/$MISS_LIMIT 分)" >&2
  if [ "$miss" -ge "$MISS_LIMIT" ]; then
    echo "[gh-actions-browser] Chromium を止めて起動し直す (systemd の Restart に任せる)" >&2
    kill "$PID" 2>/dev/null || true
    for _ in $(seq 15); do kill -0 "$PID" 2>/dev/null || break; sleep 1; done
    kill -KILL "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
    exit 1
  fi
done
wait "$PID"
