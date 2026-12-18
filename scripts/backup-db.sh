#!/usr/bin/env bash
# Nightly consistent snapshot of the OmniWatch history DB (SQLite online backup API),
# gzipped, with local retention. Optional offsite copy when OMNIWATCH_RCLONE_REMOTE is set
# (for example "gdrive-crypt:omniwatch"). Install: see docs/DEPLOYMENT.md ("Backups").
set -euo pipefail

VOLUME="${OMNIWATCH_VOLUME:-omniwatch_omniwatch-data}"
DEST="${OMNIWATCH_BACKUP_DIR:-/var/backups/omniwatch}"
KEEP_DAYS="${OMNIWATCH_BACKUP_KEEP_DAYS:-14}"
REMOTE="${OMNIWATCH_RCLONE_REMOTE:-}"

command -v sqlite3 >/dev/null || { echo "sqlite3 not installed (apt-get install -y sqlite3)" >&2; exit 1; }
SRC_DIR="$(docker volume inspect "$VOLUME" --format '{{.Mountpoint}}')"
SRC="$SRC_DIR/omniwatch.db"
[ -f "$SRC" ] || { echo "no database at $SRC" >&2; exit 1; }

mkdir -p "$DEST"
chmod 700 "$DEST"
STAMP="$(date -u +%Y%m%d-%H%M%S)"
OUT="$DEST/omniwatch-$STAMP.db"

# .backup is safe while the server is writing (WAL mode); a plain cp is not.
sqlite3 "$SRC" ".backup '$OUT'"
sqlite3 "$OUT" "PRAGMA integrity_check;" | grep -qx ok || { echo "integrity check failed: $OUT" >&2; exit 1; }
gzip -9 "$OUT"
echo "backup ok: $OUT.gz ($(du -h "$OUT.gz" | cut -f1))"

find "$DEST" -name 'omniwatch-*.db.gz' -mtime +"$KEEP_DAYS" -delete

if [ -n "$REMOTE" ]; then
  command -v rclone >/dev/null || { echo "rclone not installed" >&2; exit 1; }
  rclone copy "$OUT.gz" "$REMOTE" --quiet
  echo "offsite copy ok: $REMOTE"
fi
