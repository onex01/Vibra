# Virtio Ethernet

The driver implements the legacy PCI interface of virtio-net for PCI ID
1af4:1000. Transitional devices are usable when their legacy I/O BAR is
available. Modern-only PCI ID 1af4:1041, MMIO transport and active MSI-X are
not supported.

Two split virtqueues carry Ethernet traffic. Queue 0 receives packets and
queue 1 transmits packets. The driver negotiates only the MAC address and
link-status features. Checksum offload, segmentation offload, mergeable
receive buffers, multiqueue, indirect descriptors and event-index are
left disabled. Each packet uses a single descriptor containing the
10-byte legacy virtio-net header followed by an Ethernet frame.

## Operation

Device initialization is automatic at boot. The first usable e1000 remains
the selected interface, followed by RTL8139 and then virtio-net. The current
stack has one network interface. It does not select a route among several
adapters.

A QEMU configuration can provide a transitional adapter with the legacy
interface explicitly enabled.

    -device virtio-net-pci,disable-modern=on,netdev=net0 -netdev user,id=net0

Use ifconfig to inspect the selected MAC address and IP settings. diag net
reports virtio-net readiness, I/O base, queue sizes and packet counters.
DHCP, ARP, IPv4, ICMP, UDP, DNS, HTTP and SSH use the same Ethernet send and
receive paths as the existing cards.

## DMA and bounds

Each queue accepts a power-of-two size from 1 through 1024. Larger or malformed
queue geometries are refused. Descriptor and available rings precede a
4096-byte-aligned used ring. The queue allocation must fit the legacy 32-bit
page-frame-number register without truncation. Data buffers are physically
contiguous, page-aligned allocations with 2048 bytes per descriptor.

Receive descriptors have the device-write flag. Transmit descriptors are
read-only to the device. The driver tracks outstanding ownership and checks
used IDs before accessing per-descriptor state. A used-index advance larger
than the queue size, an invalid ID or a completion for a descriptor that is
not outstanding faults the controller. Receive lengths, Ethernet MTU and
unsupported offload flags are checked before copying to the network stack.
Queue publication and completion use memory barriers and volatile ring access.

Publishing DMA transfers ownership to the device. The controller retains all
published allocations for the life of the kernel, including failed or
unconfirmed reset states. Queue-full transmission returns immediately for the
upper protocol to retry. A receive poll processes at most one ring of rejected
frames. No spin lock spans a disk operation, input wait or halt.

The driver polls queues and requests interrupt suppression through the
available-ring flags. It does not implement interrupt delivery, hot unplug,
recovery after a fault, IOMMU isolation or protection from a device performing
DMA outside supplied buffers.

## Tests

The focused host test compiles the actual queue implementation against a
host-only DMA allocator. It checks descriptor fields, publication ordering
visible in the ring, outstanding ownership, completion, duplicate and invalid
used IDs, 16-bit wraparound, used-index overrun, layout alignment, queue-size
admission, receive lengths, offload rejection and MAC-address validation.

    bash scripts/host-test.sh --test virtio_net

Host tests do not execute port I/O or establish working traffic. A QEMU
acceptance run must separately verify real ARP, DHCP and packet exchange,
including HTTP or SSH. No physical hardware support is established by this
virtual device driver.

The acceptance target exercises forced legacy-only DHCP acquire and renew,
ICMP, truncated and complete HTTP downloads, actual OpenSSH authentication,
concurrent UDP logging, and modern-only refusal with a responsive console.

    make virtio-net-test

A default transitional adapter also participates in make ssh-test and
make netlog-test. These tests use temporary disk images.
