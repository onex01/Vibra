# Intel Wi-Fi

Vibra recognizes Intel 7260 (8086:08B1, 8086:08B2), 7265
(8086:095A, 8086:095B) and 8260 (8086:24F3, 8086:24F4).
Recognition, passive diagnostics and firmware container inspection are
implemented. Loading microcode, scanning, association, WPA authentication and
Wi-Fi packet transfer remain incomplete. Ethernet remains the available IP
transport.

## Commands

- wifi and wifi status list matching PCI devices and firmware families.
- wifi diag reports PCI command bits, BAR0 and available CSR values. Reading
  CSR requires enabled MMIO, a valid mapped BAR and a power-management
  capability reporting D0. The command leaves PCI configuration, device power,
  radio state and DMA unchanged. If these conditions cannot be confirmed, it
  reports that the CSR snapshot is unavailable.
- wifi firmware <path> reads an uncompressed .ucode file through the VFS
  and checks its TLV container. It does not load the file into the adapter.

An example using an already mounted volume follows.

    wifi status
    wifi diag
    wifi firmware /mnt/firmware/iwlwifi-7265D-29.ucode

The diagnostic command decodes hardware revision and the hardware RF-kill
state when the CSR snapshot is available. For PCI 7265 devices, a CSR hardware
type of 0x210 selects the 7265D firmware name. A missing snapshot leaves the
variant unconfirmed. PCI device ID alone does not distinguish the two firmware
families.

The firmware inspector accepts files from 88 bytes to 8 MiB and at most 8192
TLV records. It handles partial reads, verifies the header magic, record
alignment and boundaries, checks section address arithmetic, and requires
nonempty INIT and runtime sections. Unknown TLV types are skipped within the
same bounds. Reads use a 4096-byte scratch buffer and call the cancellation
poll between reads. Truncation, extra bytes after the reported file size,
malformed sections, cancellation and VFS failures return errors.

A successful inspection confirms the container structure. Device-generation
compatibility, firmware authenticity and regulatory compatibility still need
separate checks before execution. No firmware bytes are written to the
adapter by this command. Compressed .xz and .zst containers must be unpacked
before they are supplied to Vibra.

## Firmware families

| Device | Firmware name |
| --- | --- |
| Intel 7260 | iwlwifi-7260-17.ucode |
| Intel 7265 | iwlwifi-7265-17.ucode |
| Intel 7265D | iwlwifi-7265D-29.ucode |
| Intel 8260 | iwlwifi-8000C-36.ucode |

Firmware is a separate artifact and is not bundled by these changes. Supply a
firmware file obtained under its applicable redistribution terms through a
mounted filesystem. Inspecting firmware only needs read access.

## Remaining driver work

1. Implement the PCIe transport for the selected device generation, bounded
   device-ready waits, DMA allocation and cleanup after failed initialization.
2. Validate generation-specific firmware sections, upload INIT microcode and
   receive its ALIVE notification. Read and validate NVM, hardware addresses
   and regulatory information before enabling radio operations.
3. Upload runtime firmware and implement bounded command and event queues,
   interrupts or polling, receive buffers and recovery after transport errors.
4. Implement regulatory-compliant scanning, association, WPA2 key management
   through an established implementation, and the encrypted data path.
5. Connect Ethernet-format firmware traffic to the IP stack and test DHCP,
   reconnect, RF-kill, authentication failure and disconnect recovery.

## Verification

Host tests include partial reads at every fixture boundary, truncation at
every byte, malformed headers and lengths, section address overflow,
separators, missing images, cancellation, I/O errors, unknown record types
and the record-count limit. The hardware-revision decoder has a separate
7265D selection test.

Run the focused host tests from the repository root.

    bash scripts/host-test.sh --lib wifi_

These tests do not execute firmware or transmit Wi-Fi frames. ThinkPad T450
support needs a new run on the actual adapter. Record version, wifi status
and wifi diag, including unavailable CSR snapshots. QEMU and parser tests
do not establish physical hardware support.
