#!/bin/sh
# Writes down once a minute how much went through the relay, for the page
# /stats. The relay itself only counts since its start and keeps no history.
#   minutes.txt: time, seconds since the line before, bytes in, bytes out, connections
#   hours.txt:   start of the hour, bytes in, bytes out
set -u
dir=/data/stats
mkdir -p "$dir"
cd "$dir" || exit

counters() {
  wget -qT 5 -O - "http://$RELAY_METRICS/metrics" | awk '
    $1 == "relayserver_bytes_recv_total" { received = $2; found = 1 }
    $1 == "relayserver_bytes_sent_total" { sent = $2 }
    $1 == "relayserver_accepts_total" { accepted = $2 }
    $1 == "relayserver_disconnects_total" { ended = $2 }
    END { if (found) printf "%.0f %.0f %d\n", received, sent, accepted - ended }'
}

# Keeps the last lines of a file.
shorten() {
  tail -n "$2" "$1" > "$1.new" && mv "$1.new" "$1"
}

while :; do
  now=$(date +%s)
  set -- $(counters)
  if [ $# = 3 ]; then
    if read -r before received sent < last.txt 2> /dev/null; then
      # Smaller numbers than before mean that the relay started again.
      echo "$now $before $1 $received $2 $sent $3" | awk '{
        printf "%d %d %.0f %.0f %d\n", $1, $1 - $2, $3 < $4 ? $3 : $3 - $4, $5 < $6 ? $5 : $5 - $6, $7
      }' >> minutes.txt
      hour=$((before / 3600 * 3600))
      if [ "$now" -ge $((hour + 3600)) ]; then
        awk -v hour="$hour" '
          $1 >= hour && $1 < hour + 3600 { received += $3; sent += $4 }
          END { printf "%d %.0f %.0f\n", hour, received, sent }' minutes.txt >> hours.txt
        shorten minutes.txt 1500
        shorten hours.txt 1500
      fi
    fi
    echo "$now $1 $2" > last.new && mv last.new last.txt
  fi
  sleep $((60 - $(date +%s) % 60))
done
