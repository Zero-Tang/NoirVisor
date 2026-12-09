# Configuring NoirVisor
You may specify configurations to run NoirVisor.

## Summary of Configuration Values
| Value Name | Type | Description |
|---|---|---|
| CpuidPresence | Boolean | After subverting the system, `cpuid.eax=1.ecx[bit31]` will be set and reveals NoirVisor's presence. This value is default to true. |
| DebugPort | String | Specifies what debug medium will be used by NoirVisor. Supported values are `qemu_debugcon` and `serial`. |
| EnableCvmTests | Boolean | Specifies if the NoirVisor Loader runs the CVM test cases. The tests may take a long time on emulators. The UEFI watchdog timer is disabled while the tests are running. This value is default to false. |
| EnableIommu | Boolean | Specifies if IOMMU-based DMA protection. This feature is unstable. This value is default to false. |
| HideFromIntelPT | Boolean | Specifies if NoirVisor will hide VMX-related events in Intel PT packets. This value is default to false. |
| LogLevel | String or Integer | Specifies the filter level of NoirVisor's logger. Log messages less severe than this level are discarded. Supported values are `off`, `error`, `warn`, `info`, `debug` and `trace` (case-insensitive), or their respective numbers from 0 to 5. This value is default to `trace`. |
| NestedVirtualization | Boolean | Specifies if Nested Virtualization is enabled. This feature is unsupported. This value is default to false. |
| QemuDebugConPortNumber | Integer | Specifies the I/O port number of the ISA Debug Console. Commonly used values are 0xE9 and 0x402. |
| ReservedLargePages | Integer | Specifies how many 2MiB large pages NoirVisor reserves for its internal allocator upon system subversion. This is not a cap: NoirVisor may allocate more memory than this during system subversion when needed. This value is default to 0. |
| SerialBaudRate | Integer | Specifies the baud rate of serial port. Commonly used value is 115200. |
| SerialPortBase | Integer | Specifies the I/O port base of the serial port. Commonly used values are 0x3F8 and 0x2F8. |
| SerialPortNumber | Integer | Specifies the serial port number. Commonly used values are 1 and 2. |

## UEFI Runtime Driver
Configurations of NoirVisor should be compiled into special binary format file `NoirVisorConfig.bin` and placed into the root directory. You may execute the `makeueficonfig.py` script to compile your config in json format into the special binary format.
