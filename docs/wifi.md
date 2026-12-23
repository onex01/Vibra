# Intel Wi-Fi status

The initial `iwlwifi` module recognizes PCI IDs for Intel 7260 (`8086:08B1`,
`8086:08B2`), 7265 (`8086:095A`, `8086:095B`) and 8260 (`8086:24F3`,
`8086:24F4`). `wifi status` reports detected adapters and the expected firmware
family. This is identification only: firmware loading, device initialization,
802.11 scanning/association, WPA authentication, and IP configuration are not
implemented. The existing Ethernet network path does not carry raw 802.11
frames and cannot connect these adapters by itself.

Firmware families are `iwlwifi-7260-17.ucode`, `iwlwifi-7265-17.ucode`,
`iwlwifi-7265D-29.ucode`, and `iwlwifi-8000C-36.ucode` for the 8260. A 7265D
cannot safely be treated like a regular 7265: the hardware revision must be
identified before selecting firmware. Firmware is a separate binary artifact;
it must be obtained from a distributable firmware source and packaged or
loaded through an explicit Vibra firmware path.

The next integration layers are firmware parsing/loading, PCI DMA and device
transport, the iwlwifi command/event protocol, 802.11 scan and association,
WPA2 authentication, then an IP configuration path. A shell connection
command or Vibra Script example should be added once those operations exist;
presenting a script now would imply a connection API that the kernel does not
have. QEMU identification or protocol tests alone do not establish support on
physical hardware.
