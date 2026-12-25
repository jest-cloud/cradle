# dmx sizes the VM from MemAvailable, which counts file cache as free memory.
# A stack whose files outgrow about 1 GiB of cache then rereads them from disk
# forever, while the rest of the VM's memory limit stays unused. Grow to $1 MiB
# after boot, and up to $2 MiB if files are still being reread. Pages that
# nothing uses go back to the Mac by themselves. Once the disk is quiet, hand
# back most of the cache that a build or a start left behind.
want=$1 max=$2 pages=/proc/sys/vm/nr_hugepages scratch=/run/cradle-grow
field() { awk -v k="$1:" '$1 == k { print int($2 / 1024) }' /proc/meminfo; }
count() { awk -v k="$1" '$1 == k { print $2 }' /proc/vmstat; }
# Unplugging would take the cache away again.
echo N > /sys/module/virtio_mem/parameters/unplug_online || exit 1

# dmx adds several times a sudden allocation. Reserving huge pages makes one
# without writing to it. Fragmented memory has none left, so write there instead.
grow() {
  tries=0
  while total=$(field MemTotal); [ "$total" -lt "$want" ] && [ $tries -lt 12 ]; do
    tries=$((tries + 1))
    # Small steps let the Mac take back each new block before the next.
    step=$((want - total))
    [ $step -gt 3072 ] && step=3072
    spare=$(field MemAvailable)
    burst=$(((step + spare - 1024) / 6 + 64))
    [ $burst -gt $((spare / 2)) ] && burst=$((spare / 2))
    echo $((burst / 2)) > $pages
    sleep 0.2
    got=$(($(cat $pages) * 2))
    echo 0 > $pages
    if [ $got -lt $((burst / 2)) ] && mkdir -p $scratch &&
      mount -t tmpfs -o size=4g,mode=700 cradle $scratch; then
      dd if=/dev/zero of=$scratch/burst bs=1M count=$burst 2>/dev/null
      sleep 0.2
      umount $scratch
    fi
    sleep 1
  done
}

grow
reread=$(count workingset_refault_file) disk=$(count pgpgin)
while sleep 10; do
  # Pages of 4 KiB, and disk reads in KiB.
  now=$(count workingset_refault_file) read=$(count pgpgin)
  cache=$(field Cached)
  if [ $(((now - reread) / 2560)) -gt 100 ] && [ "$want" -lt "$max" ]; then
    want=$((want + 2048))
    [ $want -gt "$max" ] && want=$max
    grow
  elif [ $(((read - disk) / 10240)) -lt 5 ] && [ "$cache" -gt 3072 ]; then
    echo "$((cache - 1536))M swappiness=0" > /sys/fs/cgroup/memory.reclaim
  fi 2>/dev/null
  reread=$(count workingset_refault_file) disk=$(count pgpgin)
done
