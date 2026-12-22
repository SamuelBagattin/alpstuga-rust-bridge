# Backing up and restoring the previous firmware

Do this before the first flash if your board runs anything you may want back, such as
Espressif's ESP-IDF Thread border router example. espflash only writes the bootloader,
the partition table and the application, but the bridge's table may put its own
partitions where your previous firmware kept data (`partitions.csv` keeps the first five
entries of the ESP-IDF firmware the project started from, so that one's data stays
readable). A full flash image is the only way back to exactly where you were.

A full flash image of a board that ran a Matter controller **is a secret**: it holds
the private key of the fabric's certificate authority and the Thread network key.
Keep it outside any repository, readable only by you (`chmod 600`), and never print or
log its content.

## Back up (8 MB, before the first Rust flash)

Read the whole flash twice **while the chip stays in the ROM loader**, so that the
running firmware cannot write to its NVS between the two reads (a firmware that boots
in between legitimately changes the first NVS sector, 0x9000), then verify the image
against the chip:

```bash
umask 077; mkdir -p ~/esp/backups
B=~/esp/backups/board-$(date +%F).bin; P=/dev/cu.usbmodemXXXX
esptool --chip esp32s3 --port $P --after no-reset-stub read-flash 0 0x800000 "$B"
esptool --chip esp32s3 --port $P --before no-reset-no-sync --after no-reset-stub read-flash 0 0x800000 "$B.2"
shasum -a 256 "$B" "$B.2"          # must be identical
esptool --chip esp32s3 --port $P --before no-reset-no-sync verify-flash 0 "$B"
rm "$B.2"; shasum -a 256 "$B" > "$B.sha256"; chmod 600 "$B" "$B.sha256"
```

Keep the image and its `.sha256` outside any repository.

## Restore

This puts back everything — bootloader, partition table, application, and the previous
firmware's data (for a Matter or Thread firmware: its fabric and Thread dataset) as it
was at backup time:

```bash
B=~/esp/backups/board-YYYY-MM-DD.bin; P=/dev/cu.usbmodemXXXX
shasum -a 256 -c "$B.sha256"      # the image is intact
esptool --chip esp32s3 --port $P write-flash --flash-mode keep --flash-freq keep --flash-size keep 0x0 "$B"
esptool --chip esp32s3 --port $P verify-flash 0x0 "$B"
```

Then watch the console: the previous firmware should boot as it did before the backup
(a Thread border router, for example, becomes leader or router on its network again
within a minute or two).

Three caveats:
- **Thread frame counters go back in time.** The NVS in the image is the one of the
  backup. If the previous firmware kept running for a long time after the backup, its stored
  frame counters are behind what the neighbours last saw. OpenThread stores counters
  ahead by a margin and re-attaches through MLE, so this normally heals by itself;
  restore soon after testing to keep the gap small.
- **USB-Serial/JTAG freeze.** On this board the S3's USB-Serial/JTAG has been seen to
  stop answering after a reset (esp-idf #18996). If esptool reports "No serial data
  received", unplug and replug the USB cable.
- **A board that stops answering on the network and on USB at once** was, during R3, a
  main-stack overflow (esp-hal's stack guard → panic → halt), fixed in R3 (see
  docs/PLAN.md). A panic now reboots the bridge after 2 s; the backtrace is printed
  first, so keep a capture running to see it.
