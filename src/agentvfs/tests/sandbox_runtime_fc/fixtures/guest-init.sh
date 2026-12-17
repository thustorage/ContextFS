#!/bin/sh
mount -t proc none /proc
echo "1 4 1 7" > /proc/sys/kernel/printk 2>/dev/null || true
mount -t sysfs none /sys
mount -t devtmpfs none /dev 2>/dev/null || true
insmod /lib/modules/virtiofs.ko 2>/dev/null || true
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo FC1_GUEST_MOUNT_FAILED; reboot -f; exec /bin/sh; }
V=/mnt/vfs
exec 3< /dev/ttyS0
echo FC1_GUEST_READY
counter=0
drain_reject_go=0
while true; do
  line=""
  if ! IFS= read -r line <&3; then
    continue
  fi
  set -- $line
  cmd="${1:-}"
  case "$cmd" in
    PING)
      echo "GUEST_PONG"
      ;;
    WRITE)
      path="$2"; shift 2; value="$*"
      dir=$(dirname "$path")
      mkdir -p "$V$dir" 2>/dev/null || true
      printf '%s\n' "$value" > "$V$path"
      sync
      echo "WRITE_ACK $path"
      ;;
    READ)
      path="$2"
      echo 3 > /proc/sys/vm/drop_caches 2>/dev/null || true
      if [ -e "$V$path" ]; then
        content=$(cat "$V$path" 2>/dev/null)
        echo "READ_ACK $path $content"
      else
        echo "READ_ACK $path <missing>"
      fi
      ;;
    DRAIN_REJECT_GO)
      drain_reject_go="$2"
      echo "DRAIN_REJECT_GO_ACK $drain_reject_go"
      ;;
    DRAIN)
      seq="$2"
      sync
      counter=$((counter+1))
      echo "RBDRAIN_SYNCED seq=$seq n=$counter"
      while true; do
        goline=""
        if IFS= read -r -t 30 goline <&3; then
          set -- $goline
          if [ "${1:-}" = "GO" ] && [ "${2:-}" = "$seq" ]; then
            if [ "${drain_reject_go:-0}" -gt 0 ]; then
              drain_reject_go=$((drain_reject_go - 1))
              echo "GO_BAD seq=$seq line=$goline"
              continue
            fi
            echo "GO_ACK seq=$seq lin=${4:-}"
            break
          else
            echo "GO_BAD seq=$seq line=$goline"
            break
          fi
        else
          echo "RBDRAIN_WATCHDOG fired=1 seq=$seq"
          break
        fi
      done
      ;;
    PARK)
      seq="$2"
      echo "ATVERB $seq checkpoint {\"seq\": $seq, \"verb\": \"checkpoint\", \"label\": \"park$seq\"}"
      goline=""
      IFS= read -r goline <&3 || true
      ;;
    RAM_SET)
      ram_name="$2"; shift 2; ram_value="$*"
      eval "ram_${ram_name}=\$ram_value"
      echo "RAM_SET_ACK $ram_name"
      ;;
    RAM_GET)
      ram_name="$2"
      eval "ram_value=\${ram_${ram_name}:-}"
      echo "RAM_ACK $ram_name $ram_value"
      ;;
    EXIT)
      echo "GUEST_EXIT"
      sync
      reboot -f
      ;;
    *)
      echo "GUEST_UNKNOWN $cmd"
      ;;
  esac
done
