#!/bin/sh
# x3mem phone backup: COPY ONLY. It never deletes or changes the source files.
# Run in Termux (no root needed) after `termux-setup-storage`.
#
#   backup.sh cloud DRIVE_REMOTE:dir SERVER_REMOTE:dir
#       copy to two places with rclone (set them up with `rclone config`)
#   backup.sh archive
#       make one archive + checksum to upload yourself with an FTP app
#   backup.sh mail [folder]
#       compress and split into small parts to attach in Gmail or any mail app
#       (PART_MB, default 18; folder is relative to SRC, e.g. DCIM/Camera)
#
# 日本語: コピーのみ。元のファイルは消さず、変更もしません。
set -eu

SRC="${SRC:-$HOME/storage/shared}"
OUT="${OUT:-$SRC/Download/x3mem-backup}"

die() { echo "NG: $*" >&2; exit 1; }

[ -d "$SRC" ] || die "$SRC not found (run termux-setup-storage)"

case "${1:-}" in
cloud)
    [ $# -eq 3 ] || die "give two destinations: cloud DRIVE:dir SERVER:dir"
    command -v rclone >/dev/null || die "rclone not found (pkg install rclone)"
    [ "${2%%:*}" != "${3%%:*}" ] || die "use two different remotes"
    failed=0
    for dest in "$2" "$3"; do
        echo "== copy -> $dest"
        # copy, never sync: nothing is removed on either side.
        # --download compares real contents (FTP has no checksums).
        if rclone copy "$SRC" "$dest" --exclude 'Android/data/**' --exclude 'Android/obb/**' --progress &&
            rclone check "$SRC" "$dest" --exclude 'Android/data/**' --exclude 'Android/obb/**' --one-way --download; then
            echo "OK: $dest"
        else
            echo "NG: $dest" >&2
            failed=1
        fi
    done
    [ "$failed" -eq 0 ] || die "backup NOT complete. Do not unlock or reset the phone."
    echo "OK: both copies verified."
    ;;
archive)
    mkdir -p "$OUT"
    name="phone-$(date +%Y%m%d-%H%M%S).tar.gz"
    tar -czf "$OUT/$name" -C "$SRC" \
        --exclude=./Android/data --exclude=./Android/obb \
        --exclude=./Download/x3mem-backup . || die "archive failed (free space?)"
    tar -tzf "$OUT/$name" >/dev/null || die "archive is broken"
    (cd "$OUT" && sha256sum "$name" >"$name.sha256")
    echo "OK: $OUT/$name"
    echo "This file is still ON THE PHONE: it is not a backup until it is elsewhere."
    echo "Upload it (and .sha256) with FTPS/SFTP, then check the size on the server."
    ;;
mail)
    sub="${2:-.}"
    mb="${PART_MB:-18}"
    [ -d "$SRC/$sub" ] || die "$SRC/$sub not found"
    dir="$OUT/mail-$(date +%Y%m%d-%H%M%S)"
    mkdir -p "$dir"
    { tar -czf - -C "$SRC" --exclude=./Android/data --exclude=./Android/obb \
        --exclude=Android/data --exclude=Android/obb \
        --exclude=./Download/x3mem-backup --exclude=Download/x3mem-backup "$sub" ||
        : >"$dir/FAILED"; } | split -b "${mb}m" -a 4 - "$dir/phone.tar.gz.part-"
    [ ! -e "$dir/FAILED" ] || die "archive failed (free space?): $dir is NOT a backup"
    cat "$dir"/phone.tar.gz.part-* | tar -tzf - >/dev/null || die "parts are broken: $dir"
    (cd "$dir" && sha256sum phone.tar.gz.part-* >SHA256SUMS.txt)
    cat >"$dir/RESTORE.txt" <<'TXT'
Put ALL parts in one folder, then:
全部の分割ファイルを1つのフォルダーに集めてから:
  Linux/Mac/Termux:  sha256sum -c SHA256SUMS.txt && cat phone.tar.gz.part-* > phone.tar.gz
  Windows (cmd):     copy /b phone.tar.gz.part-* phone.tar.gz
TXT
    set -- "$dir"/phone.tar.gz.part-*
    echo "OK: $# part(s) of up to ${mb} MB in $dir"
    echo "Attach one part per mail and send it to yourself. Also attach SHA256SUMS.txt and RESTORE.txt."
    echo "1通に1ファイルずつ添付して自分宛てに送り、全部届いたことを確認してください。"
    echo "These parts are still ON THE PHONE: not a backup until every part has arrived."
    echo "Mail is not encrypted end to end, and Gmail and Drive share one storage quota."
    ;;
*)
    die "usage: backup.sh cloud DRIVE:dir SERVER:dir | archive | mail [folder]"
    ;;
esac

cat <<'EOF'
NOT included: app-private data (chats, game saves, authenticator keys, banking),
SMS, contacts. Move those with each app's own transfer or cloud function.
含まれないもの: アプリ内部のデータ（トーク・ゲーム・認証アプリ・銀行）、SMS、連絡先。
各アプリの引き継ぎ機能を必ず使ってください。
EOF
