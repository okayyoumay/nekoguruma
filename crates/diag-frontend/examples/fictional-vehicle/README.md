# Fictional Vehicle: Nekoguruma Motors "Mikeneko"

The diagnostic communication of a vehicle that does not exist, for simulation tests (design 13.4).
Its manufacturer, model, part numbers, identifiers, data, DTC meanings and seed/key algorithms are
invented; nothing here describes a real vehicle. The choices follow what is common practice and
what the standards leave to the vehicle manufacturer, so that a test against it exercises the same
shapes a real vehicle has: a gateway in front of the ECUs, optional ECUs, variants, ECU-specific
data, routines behind security access and reprogrammable ECUs.

Standards the choices follow (clause numbers refer to these editions; the text paraphrases them):

- ISO 14229-1 (2026): the services (the clauses in section 4's table), negative response codes
  (Annex A.1), data identifier and routine identifier ranges (Annex C.1, Annex F) and DTC status
  bits (Annex D.2)
- ISO 14229-2 (2021): session layer timings (clause 9.2, Table 4; clause 9.5, Table 5)
- ISO 15765-2 (2024): segmentation and flow control over CAN (clause 9, with the block size and
  minimum separation time of 9.6.5.3 and 9.6.5.4) and normal addressing (10.3.2)
- ISO 22901-1 (2008) 7.3.10: the vehicle information model the vehicle definition (section 9)
  follows (ADR-326)

Each ECU is one ECU definition directory in the CSV format of `../../docs/csv-tables.md`.
`identify.star` is one read procedure that every ECU declares the services for. `sim/` holds a
`sim-ecu` configuration (`EcuConfig`) for each ECU of one example vehicle, and
`crates/diag-frontend/tests/fictional_vehicle.rs` converts every directory, checks the vehicle-wide
rules below and runs the identification against `sim-ecu`. `write-coding.star` is the engine
controller's coding change (section 11); only the engine controller's tables declare the
`requestSeed` and `sendKey` services it needs. `actuator-test.star` is the engine controller's
actuator test (section 11), and only its tables declare IO control items.

## 1. Vehicle Identification

| Information | Values |
|---|---|
| OEM | `Nekoguruma Motors` |
| Vehicle model | `Mikeneko` |
| Model year | `2027`, `2028` |
| Vehicle type | `MK-M` (manual transmission, no transmission controller), `MK-A` (six-speed automatic) |

The VIN is 17 characters. Positions:

| Positions | Content | Values |
|---|---|---|
| 1-3 | Manufacturer code (invented) | `NGR` |
| 4-5 | Model | `MK` (Mikeneko) |
| 6 | Body | `S` (sedan) |
| 7 | Transmission | `M` manual, `A` automatic |
| 8 | Engine | `1` (1.5 l petrol) |
| 9 | Check character | `0` (not computed) |
| 10 | Model year | `V` 2027, `W` 2028 |
| 11 | Plant | `K` |
| 12-17 | Serial number | digits |

The example vehicle of `sim/` is `NGRMKSA10VK000123`: a 2027 automatic.

## 2. Network

```text
  OBD connector (diagnostic CAN)
            |
     +------+------+
     |  gateway    |  CGW 0x710 / 0x718
     +--+---+---+--+
        |   |   |
        |   |   +-- body CAN ........ BCM 0x740 / 0x748, IPC 0x720 / 0x728
        |   +------ chassis CAN ..... ABS 0x760 / 0x768, EPS 0x730 / 0x738
        +---------- powertrain CAN .. ECM 0x7E0 / 0x7E8, TCM 0x7E1 / 0x7E9 (MK-A only)
```

Every bus runs at 500 kbit/s with 11-bit identifiers and normal addressing (ISO 15765-2 (2024)
10.3.2). The
gateway routes the diagnostic identifiers below between the diagnostic CAN and the internal buses
unchanged, so a tester sees one bus; routing adds no protocol of its own. All ECUs listen on the
functional identifier `0x7DF`. Flow control (ISO 15765-2 (2024) 9.6.5.3, 9.6.5.4): block size 0
(no further flow control frames), STmin 0 (`CP_BlockSize`, `CP_StMin`).

| Role | Directory | Variants | Request | Response | Bus | Optional | Reached through |
|---|---|---|---|---|---|---|---|
| `gateway` | `cgw` | `cgwV1` | `0x710` | `0x718` | diagnostic | no | (direct) |
| `engine` | `ecm` | `ecmV1`, `ecmV2` | `0x7E0` | `0x7E8` | powertrain | no | `gateway` |
| `transmission` | `tcm` | `tcmAt6V1` | `0x7E1` | `0x7E9` | powertrain | yes (MK-A only) | `gateway` |
| `brakes` | `abs` | `absEscV1` | `0x760` | `0x768` | chassis | no | `gateway` |
| `steering` | `eps` | `epsV1` | `0x730` | `0x738` | chassis | no | `gateway` |
| `body` | `bcm` | `bcmStandard`, `bcmPremium` | `0x740` | `0x748` | body | no | `gateway` |
| `cluster` | `ipc` | `ipcV1` | `0x720` | `0x728` | body | no | `gateway` |

The engine and transmission controllers use the identifier pairs that legacy OBD addressing gives
the first two ECUs, so the engine controller is reached on the identifiers `sim-vci` simulates.

Variant identification (design 8.9.1, `variant_patterns.csv`): the engine controller's variants
are told apart by the first two characters of the software version (`1.` and `2.`), the body
controller's by the spare part number (`MK-BCM-0001` standard grade, `MK-BCM-0002` premium grade
with keyless entry), and each single-variant ECU matches on its own spare part number.

## 3. Timing and Sessions

| Parameter | Value | Source |
|---|---|---|
| P2server_max | 50 ms | ISO 14229-2 (2021) 9.2, Table 4, recommended value |
| P2*server_max | 5000 ms | the same |
| S3server | 5000 ms | ISO 14229-2 (2021) 9.5, Table 5 |
| P2* of eraseMemory and checkProgrammingDependencies | 10000 ms | this vehicle |

| Session | Value | ECUs |
|---|---|---|
| default | `0x01` | all |
| programming | `0x02` | ECM, TCM |
| extended | `0x03` | all |

A non-default session falls back to the default session after S3server without a request; the
tester keeps it with TesterPresent (`3E 00`). Any session change relocks security access.

## 4. Services

Every ECU supports these services. A service not listed gets NRC `0x11`.

| SID | Service (ISO 14229-1 (2026)) | Sub-functions / parameters | Session | Security | Behind a locked gateway |
|---|---|---|---|---|---|
| `0x10` | DiagnosticSessionControl (9.2) | `01`, `03`; `02` on ECM and TCM | all | none | allowed |
| `0x11` | ECUReset (9.3) | `01` hard, `02` key off/on, `03` soft | all | none | allowed |
| `0x14` | ClearDiagnosticInformation (11.2) | group `FFFFFF` or one DTC | all | none | allowed |
| `0x19` | ReadDTCInformation (11.3) | `02` by status mask, `0A` supported DTCs | all | none | allowed |
| `0x22` | ReadDataByIdentifier (10.2) | up to 8 DIDs per request | all | none | allowed |
| `0x27` | SecurityAccess (9.4) | `01` requestSeed, `02` sendKey | extended, programming | - | allowed |
| `0x2E` | WriteDataByIdentifier (10.7) | writable DIDs (section 6) | per DID (extended for every writable DID) | per DID | refused |
| `0x2F` | InputOutputControlByIdentifier (12.2, Annex E) | ECM only: `1100` to `1102` (section 6.3) | extended | level 1 | refused |
| `0x31` | RoutineControl (13.2) | per routine (section 6) | per routine | per routine | refused |
| `0x34` | RequestDownload (14.2) | ECM, TCM | programming | level 1 | refused |
| `0x36` | TransferData (14.4) | ECM, TCM | programming | level 1 | refused |
| `0x37` | RequestTransferExit (14.5) | ECM, TCM | programming | level 1 | refused |
| `0x3E` | TesterPresent (9.7) | `00` | all | none | allowed |

The engine controller's tables declare the two SecurityAccess sub-functions as the services
`requestSeed` and `sendKey` (besides the bare `securityAccess` service), so that a procedure can
send them with `diag.request` (section 11).

Negative responses (ISO 14229-1 (2026) Annex A.1) every ECU may give: `0x12`, `0x13`, `0x22`,
`0x24`, `0x31`, `0x33` and `0x7F`; for SecurityAccess also `0x35`, `0x36` and `0x37`; behind the
gateway also `0x34` (section 5). Routines add the condition codes listed with them (`0x83` engine
running, `0x88` vehicle moving).

## 5. Gateway Lock

The gateway protects the ECUs behind it against changes. While it is locked, a request to an ECU
behind it for a service marked "refused" in section 4 is answered with NRC `0x34`
(authenticationRequired); reads, DTC reads and clears, session changes, resets, SecurityAccess and
TesterPresent pass. This is the behaviour `sim-ecu` gives with `require_gateway_auth` set.

To unlock it, the tester opens the extended session on the gateway and passes its security access
(level 1, section 7). The gateway stays unlocked while it stays in the extended session: a session
change, an ECU reset of the gateway or S3server without a request locks it again. A tester keeps it
open as an access target (ADR-325), with TesterPresent or by reading DID `F186`, which also shows a
relock. DID `0100` reports the lock state.

## 6. Data, Routines and DTCs

### 6.1 Identification DIDs (every ECU)

| DID | Name | Format |
|---|---|---|
| `F186` | activeSession | 1 byte, the session value of section 3 |
| `F187` | sparePartNumber | 11 ASCII characters, `MK-<ECU>-<4 digits>` |
| `F189` | softwareVersion | 5 ASCII characters, `n.n.n` |
| `F18C` | ecuSerialNumber | 10 ASCII characters |
| `F190` | vin | 17 ASCII characters; writable on ECM and BCM (extended session, level 1) |
| `F197` | systemName | 8 ASCII characters, padded with spaces |

`F187`, `F189` and `F190` are each ECU's identity values (`identity.csv`). ECM and TCM also report
`FD00` flashState (phase 1 byte, block number 4 bytes, bytes received 4 bytes, as `sim-ecu`
reports it), the state check a resumed download starts with (design 8.2.5).

The DIDs below are in the vehicle manufacturer range (ISO 14229-1 (2026) Annex C.1), all big
endian. "Raw" gives the conversion from the transmitted value.

### 6.2 Gateway (CGW)

| DID | Name | Format |
|---|---|---|
| `0100` | gatewayLockState | 1 byte: 0 locked, 1 unlocked |
| `0101` | busStatus | bits 0, 1, 2: powertrain, chassis, body bus off |

| DTC | Meaning |
|---|---|
| `U0100-00` | No messages received from the engine controller |
| `U0101-00` | No messages received from the transmission controller |
| `U0121-00` | No messages received from the brake controller |
| `U0131-00` | No messages received from the steering controller |
| `U0140-00` | No messages received from the body controller |
| `U0155-00` | No messages received from the instrument cluster |
| `U1001-00` | Powertrain CAN bus off |

### 6.3 Engine (ECM)

| DID | Name | Format |
|---|---|---|
| `1000` | engineSpeed | uint16, raw / 4 rpm |
| `1001` | coolantTemperature | uint8, raw - 40 °C |
| `1002` | intakeAirTemperature | uint8, raw - 40 °C |
| `1003` | vehicleSpeed | uint8, km/h |
| `1004` | throttlePosition | uint8, raw × 100 / 255 % |
| `1005` | batteryVoltage | uint16, raw / 100 V |
| `1006` | engineRunning | uint8: 0 no, 1 yes |
| `1010` | fuelRailPressure | uint16, raw × 10 kPa; `ecmV2` only |
| `1100` | coolingFan | 2 bytes: duty cycle (uint8, %), relay (uint8: 0 off, 1 on); IO control |
| `1101` | idleSpeedTarget | uint16, rpm; IO control |
| `1102` | fuelPumpRelay | uint8: 0 off, 1 on; IO control |
| `0120` | engineCoding | 4 bytes: market (uint8: 0 domestic, 1 export), options (uint8 bit mask: bit 0 start-stop, bit 1 cruise control, the other bits reserved), target idle speed (uint16, rpm); both variants; writable (extended session, level 1) |

The coding DID `0120` is the vehicle's configuration data of the engine controller: ReadDataByIdentifier
(ISO 14229-1 (2026) 10.2) reads it in every session, and WriteDataByIdentifier (10.7) changes it in
the extended session after security access level 1 (section 7), like the VIN, and, as every write
(section 4), only while the gateway is unlocked (section 5). The options are one byte because the
definition format takes a writable record's fields as whole bytes.

`1100` to `1102` are the engine controller's IO control items (InputOutputControlByIdentifier,
ISO 14229-1 (2026) 12.2; the control parameter values are in Annex E). Both variants have them,
and each DID is read in every session with ReadDataByIdentifier. Control needs the extended
session and security level 1, and, as every change (section 4), an unlocked gateway.
returnControlToECU is available for each item.

| DID | Item | Controls besides returnControlToECU | Time limit |
|---|---|---|---|
| `1100` | coolingFan | resetToDefault, freezeCurrentState, shortTermAdjustment | 30 s |
| `1101` | idleSpeedTarget | freezeCurrentState, shortTermAdjustment | 30 s |
| `1102` | fuelPumpRelay | resetToDefault, shortTermAdjustment | 10 s |

The record of `1100` has two fields, so every request for it ends with a one-byte enable mask,
bit 7 for the duty cycle and bit 6 for the relay (12.2.2.3). The other items have one field and no
mask. The record follows the control parameter in a request and in a response.

Control returns to the engine controller:

- on returnControlToECU, for the fields its mask selects;
- when the extended session ends, by a change to another session or by S3server without a
  request (ISO 14229-1 (2026) 9.2.1; section 3);
- when security is relocked, which every session change does, a restart of the extended session
  included, and an ECU reset (section 7);
- when the item's time limit has passed since the last request that took control of it. The
  simulator enforces the limit, counted so. The definition also gives it to the tool as the
  longest it may hold control, which the agent enforces counted from the first request that took
  control (design 8.2.5).

| Routine | Name | Sub-functions | Session | Security | Result |
|---|---|---|---|---|---|
| `0201` | throttleAdaptationReset | start | extended | level 1 | 1 byte: 0 completed, else failed; NRC `0x83` while the engine runs |
| `0202` | idleSpeedLearn | start, results | extended | none | results: 0 not started, 1 running, 2 completed, 3 aborted; NRC `0x88` while moving |
| `0210` | purgeValveTest | start, stop, results | extended | level 1 | start: duration in s (1 byte); results: state as `0202`; NRC `0x83` while the engine runs |
| `FF00` | eraseMemory | start | programming | level 1 | |
| `FF01` | checkProgrammingDependencies | start | programming | none | 1 byte: 0 image correct, else incorrect |

A running `0210` also ends when the engine controller returns to the default session.

The definition lists the negative responses that show an item or a routine is no longer held, which
the agent's cleanup reads (design 8.2.5): for each IO control item, `0x7F`
(serviceNotSupportedInActiveSession) to returnControlToECU, since outside the extended session the
engine controller has no IO control and holds none; for `purgeValveTest`, `0x24`
(requestSequenceError) to stopRoutine, which the engine controller answers when the routine is not
running, such as after its 5 s run time. A stopRoutine outside the extended session is answered
`0x31` (requestOutOfRange), which is not listed, since it does not show that the routine ended.

| DTC | Meaning |
|---|---|
| `P0117-00` | Coolant temperature sensor signal below its range |
| `P0122-00` | Throttle position sensor signal below its range |
| `P0300-00` | Misfire detected on several cylinders |
| `P0301-00` | Misfire detected on cylinder 1 |
| `P0562-00` | Supply voltage low |
| `U0101-00` | No messages received from the transmission controller |

### 6.4 Transmission (TCM, MK-A only)

| DID | Name | Format |
|---|---|---|
| `2000` | selectorPosition | uint8: 0 P, 1 R, 2 N, 3 D, 4 M |
| `2001` | currentGear | uint8: 0 neutral, 1 to 6, `FF` reverse |
| `2002` | fluidTemperature | uint8, raw - 40 °C |
| `2003` | inputShaftSpeed | uint16, rpm |
| `2004` | outputShaftSpeed | uint16, rpm |

| Routine | Name | Sub-functions | Session | Security | Result |
|---|---|---|---|---|---|
| `0301` | shiftAdaptationReset | start | extended | level 1 | 1 byte: 0 completed, else failed; NRC `0x83` while the engine runs |
| `FF00`, `FF01` | as on the ECM | | | | |

| DTC | Meaning |
|---|---|
| `P0711-00` | Transmission fluid temperature signal implausible |
| `P0715-00` | Input shaft speed signal missing |
| `P0720-00` | Output shaft speed signal missing |
| `U0100-00` | No messages received from the engine controller |

### 6.5 Brakes (ABS)

| DID | Name | Format |
|---|---|---|
| `3000` | wheelSpeeds | 4 × uint16 (front left, front right, rear left, rear right), raw / 100 km/h |
| `3001` | brakePressure | uint16, raw / 10 bar |
| `3002` | yawRate | int16, raw / 100 °/s |
| `3003` | lateralAcceleration | int16, raw / 100 m/s² |
| `3004` | brakePedalPressed | uint8: 0 no, 1 yes |

| Routine | Name | Sub-functions | Session | Security | Parameters and result |
|---|---|---|---|---|---|
| `0401` | pumpMotorTest | start, stop, results | extended | level 1 | start: duration in s (1 byte); results: state as `0202`; NRC `0x88` while moving |
| `0402` | brakeBleeding | start, stop, results | extended | level 1 | start: circuit 1 to 4 (1 byte); results: state as `0202`; NRC `0x88` while moving |

| DTC | Meaning |
|---|---|
| `C1011-00` | Front left wheel speed sensor signal missing |
| `C1012-00` | Front right wheel speed sensor signal missing |
| `C1013-00` | Rear left wheel speed sensor signal missing |
| `C1014-00` | Rear right wheel speed sensor signal missing |
| `C1020-00` | Hydraulic pump motor circuit fault |

### 6.6 Steering (EPS)

| DID | Name | Format |
|---|---|---|
| `4000` | steeringAngle | int16, raw / 10 ° |
| `4001` | steeringTorque | int16, raw / 100 N·m |
| `4002` | motorCurrent | uint8, A |
| `4003` | angleSensorCalibrated | uint8: 0 no, 1 yes |

| Routine | Name | Sub-functions | Session | Security | Result |
|---|---|---|---|---|---|
| `0501` | steeringAngleCalibration | start, results | extended | level 1 | results: state as `0202`; NRC `0x88` while moving |

| DTC | Meaning |
|---|---|
| `C1301-00` | Steering angle sensor not calibrated |
| `C1302-00` | Steering torque signal implausible |
| `C1310-00` | Assist motor overcurrent |

### 6.7 Body (BCM)

| DID | Name | Format |
|---|---|---|
| `5000` | doorStatus | bits 0 to 4: driver, passenger, rear left, rear right door, tailgate open |
| `5001` | exteriorLamps | bits 0 to 4: low beam, high beam, left turn, right turn, position lamps |
| `5002` | ignitionState | uint8: 0 off, 1 accessory, 2 on, 3 cranking |
| `5010` | registeredKeys | uint8; `bcmPremium` only |
| `5100` | bodyConfiguration | 3 × uint8 (0 off, 1 on): automatic headlamps, daytime running lamps, automatic door lock; writable (extended session, level 1) |

| Routine | Name | Sub-functions | Session | Security | Parameters |
|---|---|---|---|---|---|
| `0601` | exteriorLampTest | start, stop | extended | none | start: lamp number (1 byte) |

| DTC | Meaning |
|---|---|
| `B1201-00` | Driver door switch signal implausible |
| `B1310-00` | Left low beam circuit open |
| `B1311-00` | Right low beam circuit open |
| `B1402-00` | Keyless entry antenna circuit fault; `bcmPremium` only |

### 6.8 Instrument Cluster (IPC)

| DID | Name | Format |
|---|---|---|
| `6000` | odometer | uint32, raw / 10 km |
| `6001` | fuelLevel | uint8, raw / 2 % |
| `6002` | serviceDistanceRemaining | int16, raw × 10 km; negative when the service is overdue |
| `6003` | displayLanguage | uint8: 0 English, 1 Japanese; writable (extended session, no security) |

| Routine | Name | Sub-functions | Session | Security |
|---|---|---|---|---|
| `0701` | serviceReminderReset | start | extended | none |

| DTC | Meaning |
|---|---|
| `B1601-00` | Fuel level sensor signal out of range |
| `B1610-00` | Display backlight failure |

### 6.9 DTC Format

DTCs are 3 bytes: the two-byte code (the letter in the top two bits, `P` 00, `C` 01, `B` 10,
`U` 11, then the four digits) and a failure type byte, so `P0301-00` is `030100` and `C1011-00`
is `501100`. The powertrain controllers and the gateway use codes of the generic ranges with
meanings of this vehicle's own; the chassis and body ECUs use the manufacturer ranges (`C1`, `B1`).
The status byte has the eight bits of ISO 14229-1 (2026) Annex D.2; every ECU supports all of them
(availability mask `FF`). No ECU declares snapshot or extended data.

## 7. Security Access

One level per ECU, level 1 (requestSeed `01`, sendKey `02`), in the extended and programming
sessions. The seed is 4 bytes, never zero, and new for every requestSeed; the key is the seed XOR
the ECU's mask, big endian:

| ECU | Mask |
|---|---|
| CGW | `4E47524D` |
| ECM | `5A5A5A5A` |
| TCM | `3C3C3C3C` |
| ABS | `A5A5A5A5` |
| EPS | `0F0F0F0F` |
| BCM | `C3C3C3C3` |
| IPC | `96969696` |

The third false key in a row returns NRC `0x36` and starts a 10 s delay, during which requestSeed
returns NRC `0x37` (ISO 14229-1 (2026) 9.4.1 leaves the length to the manufacturer). A power cycle
or ECU reset clears the counter. The ECM's mask is the one `sim-ecu` uses; its tables declare
`requestSeed` (seed, 4 bytes; NRC `0x37`) and `sendKey` (key, 4 bytes; NRC `0x35`, `0x36`), which
`write-coding.star` sends (section 11).

## 8. Reprogramming (ECM, TCM)

| | ECM | TCM |
|---|---|---|
| Flash session id | 1 | 1 |
| Application segment | `00000000`, 256 KiB | `00000000`, 128 KiB |
| Block payload | 256 bytes (maxNumberOfBlockLength 258) | the same |
| RequestDownload formats | dataFormatIdentifier `00`, addressAndLengthFormatIdentifier `44` | the same |
| Steps | programming session, security access, eraseMemory, RequestDownload, TransferData, RequestTransferExit, checkProgrammingDependencies, ECUReset | the same |
| Recovery | session timeout 5000 ms, teardown margin 1000 ms, startup 2000 ms, confirmation window 3000 ms, 3 version reads, NRC `0x22` means no valid application | the same |

Preconditions (design 8.9.1): supply voltage 12.0 to 15.0 V, external supply connected, ignition
on, engine stopped, vehicle stationary. The ECM reads the voltage (DID `1005`, raw 1200 to 1500),
the engine state (`1006`) and the speed (`1003`) itself; the TCM takes them all from the agent's
inputs. The gateway is unlocked first (section 5).

## 9. Vehicle Definition

The vehicle definition of ADR-326 (design 8.8.2), which has no supply format yet:

- Identification values: section 1. Matching rules: VIN positions 4-5 `MK` give the model,
  position 7 the vehicle type (`M` `MK-M`, `A` `MK-A`) and position 10 the model year (`V` 2027,
  `W` 2028), all read from the engine controller's `vin` field (`vin.read`).
- ECU entries: the roles of section 2, each with its one ECU definition, `transmission`
  optional, every entry but `gateway` reached through `gateway`.

## 10. Simulation

`sim/<ecu>.json` configures `sim-ecu` as each ECU of `NGRMKSA10VK000123` (a 2027 MK-A, premium
grade body controller), with a few stored DTCs; the ECUs behind the gateway set
`require_gateway_auth`. `sim-ecu` answers what all of them have in common: the sessions, ECUReset,
the DTC services, `F186`, `F187`, `F189`, `F190`, `FD00`, security access with the ECM's mask,
and the reprogramming of section 8 with the routines `FF00` and `FF01`. Only `sim/ecm.json`
configures IO control items and a further routine; the other ECUs' simulators answer
InputOutputControlByIdentifier (`0x2F`) with NRC `0x7F` outside the extended session and `0x31`
in it (`0x34` first behind the locked gateway), not with the `0x11` of section 4.

`sim/ecm.json` configures the IO control items `1100` to `1102` of section 6.3, with the same
security level and time limits, at rest (fan off, idle speed target 800 rpm, pump relay off), and
the routine `0210`, whose results report it completed and which ends by itself 5 s after its
start, the duration `actuator-test.star` asks for. The simulator refuses its start with NRC
`0x83` when the configuration's `engine_running` is set, which the file sets to false; that flag is
separate from the value of DID `1006`. With the gateway locked the engine controller answers
`0x2F` and `0x31` with NRC `0x34`.

`sim/ecm.json` also declares the engine controller's own DIDs of section 6.3 as configured data
identifiers (`crates/sim-ecu/docs/simulated-ecu.md`): `1000` to `1006` with the readings of a
parked car with the ignition on and the engine stopped (so the reprogramming preconditions of
section 8 hold), and the coding DID `0120` (domestic, start-stop on, cruise control off, idle
speed 800 rpm) with its write conditions: extended session and security level 1, the mask `5A5A5A5A`
set explicitly. `1010` is left out: a configuration serves one variant (`ecmV1`, software version
`1.0.1`), and `1010` belongs to `ecmV2`.

A coding write is answered with NRC `0x34` until the gateway authentication is set, which a test
does with `SimEcu::gateway_authenticated` and a job through `sim-vci`'s `set_gateway_authentication`
control command (`crates/sim-vci/docs/simulated-vci.md`). With it set, `sim-ecu` checks the DID's
session (NRC `0x31` outside the extended session: the session condition is the DID's, section 4,
so the answer is the DID-level one of ISO 14229-1 (2026) 10.7.4), then the record's length (NRC
`0x13`), then the security level (NRC `0x33` while locked); a write that passes replaces the stored
value, and a read returns it. The simulator does not check the values: a market other than 0 or 1,
or a reserved option bit, is stored as written.

The ECM's tables declare `requestSeed` and `sendKey` for `write-coding.star` (section 11);
`sim-ecu` already answers the requests.

`sim-ecu` does not answer `F18C`, `F197`, `1010`, the engine controller's routines `0201` and `0202`,
the other ECUs' DIDs and routines of section 6,
or the other ECUs' masks, and `sim-vci` simulates one ECU on the engine controller's identifiers;
`identify.star` and the vehicle test therefore use the common part, and the coding tests use the
engine controller.

## 11. Procedures

`identify.star` (section 1) only reads. `write-coding.star` is the one procedure of the vehicle
that changes configuration data: it sets the cruise-control option (bit 1 of the options byte of
DID `0120`, section 6.3) of the engine controller and leaves the market and the target idle speed
as they are. It is converted with the ECM definition (both variants) and run as a configuration
write job; the gateway's authentication (section 5) is a prerequisite the procedure does not
establish: it is not one of its steps.

Steps:

1. Read the coding in the default session and keep it as the saved value. A refused read, or
   one whose response is not the full 7 bytes (SID, DID and the 4-byte record), ends the
   procedure as `READ_CODING`; every read of the coding checks the length before it takes a field.
2. If the cruise-control bit is already set, finish; nothing is sent.
3. Open the extended session (`SESSION` when refused).
4. Request the seed and, unless it is all zero (the level is already unlocked, ISO 14229-1 (2026)
   9.4.1), send the key, the seed XOR `5A5A5A5A` (section 7). A refusal of either, or a seed answer that is not the full 6 bytes (SID, level and the 4-byte seed), is `SECURITY`.
5. Write the coding with the bit set and the other fields as read, then read it back. When the
   read-back is the written value the procedure finishes.
6. Otherwise decide. A refused write gets a read first: when the coding equals the saved value
   the procedure ends as `WRITE_REFUSED` and nothing more is sent; any other state (changed,
   unreadable, or a read of the wrong length) is rolled back. The roll-back writes the saved value
   and reads it back: a refused roll-back write ends the procedure as `ROLLBACK_REFUSED`, a
   read-back that is not the saved value as `ROLLBACK_UNCONFIRMED`, and a confirmed one as
   `CODING_ROLLED_BACK`.

Outcome codes (`diag.fail`), in order of occurrence:

| Code | Meaning | Coding afterwards |
|---|---|---|
| `READ_CODING` | the first read failed | untouched |
| `SESSION` | the extended session was refused | untouched |
| `SECURITY` | the seed or the key was refused | untouched |
| `WRITE_REFUSED` | the write was refused and the coding reads as saved | as saved |
| `CODING_ROLLED_BACK` | the new value did not read back (or the write was refused with the coding changed); the saved value is back and confirmed | as saved |
| `ROLLBACK_REFUSED` | the saved value could not be written back | unknown, needs a person |
| `ROLLBACK_UNCONFIRMED` | the saved value was written back but did not read back | unknown, needs a person |

Steps 1 to 4 come before the first write, in `main`; from the
first write to the end, the write, the read-back, the roll-back, the confirming read and every
`diag.fail` after the write are one `# @section uninterruptible` function that returns nothing and
is the last statement of `main` (ADR-330). Consequences:

- A cancel set during the section is taken after it: the procedure ends on its own outcome, so a
  cancelled job never leaves a half-written coding behind. A cancel before the first write is taken
  at the next interruptible point and the coding is untouched.
- A lost answer to the write (it may have reached the ECU) ends the job on site with the runner's
  unconfirmed-request ending (ADR-392), and a read-back or confirming read whose repeats run out
  ends the job with the host error; in both the coding is unknown.
- A crash of the agent or the worker inside the section: the restart does not continue from a
  checkpoint inside an uninterruptible section of a plain procedure (ADR-335 item 5), so the job is
  not resumed into the middle of it; the crashed job ends on site and a person starts a new job,
  and the coding may be the new, the saved or an unconfirmed value. A crash between the raw `0x27`
  requests and the write also ends on site, since those requests are unsafe outside every section
  (Starlark subset 4.6). A new run reads the coding first (step 1): one that already has the bit
  finishes at step 2, one that has not runs again from the start.
- The ECU leaves the extended session after S3server without a request (section 3); the worker's
  tester present keeps it while the procedure runs. A session lost between the unlock and the write
  shows as a refused write, which the decision of step 6 handles.

The seed and the key are raw `0x27` requests (`diag.request` of the `requestSeed` and `sendKey`
services), not `diag.security_access`: the agent refuses the SecurityAccess instruction until the
host has a key source (ADR-259), and for a simulator the key rule is the ECM's mask above. When the
host computes keys, the two requests become one `diag.security_access(0x01)`.

Tests: `crates/diag-frontend/tests/fictional_vehicle.rs` converts the procedure for both ECM
variants, checks its shape and dry-runs every path with scripted answers; the job against the
simulators (gateway not authenticated, authenticated, repeated) is
`crates/j2534-0404-service/tests/agent_write_coding.rs`. The roll-back path is not run against the
simulators yet.

### Actuator Test

`actuator-test.star` declares itself an actuator test (`# @actuatorTest`, ADR-558), so it runs as
a job of that kind, after on-site approval. It is converted with the ECM definition (both
variants); the gateway's authentication (section 5) is a prerequisite it does not establish.

1. Open the extended session (`SESSION` when refused).
2. Unlock security level 1 with the raw `0x27` requests of `write-coding.star` (`SECURITY`).
3. Adjust the cooling fan (`1100`, enable mask `C0`) to 80 % with the relay on, wait 3 s and
   return control to the engine controller (mask `C0`). A refused adjustment returns control
   and ends as `FAN_ADJUST`; a refused return ends as `FAN_RETURN`. After a refused return the
   procedure opens the default session, which ends the control (section 6.3), before it fails.
4. Start the purge valve test (`0210`, 5 s) and request its results up to 20 times, 500 ms
   apart, until they report it completed. A refused start (`PURGE_START`), results that cannot
   be read (`PURGE_RESULTS`), a state that is neither running nor completed (`PURGE_ABORTED`)
   and a test still running after the last request (`PURGE_TIMEOUT`) each stop the routine before
   the procedure fails. A refused stop is followed by the default session, which ends the routine
   (section 6.3).

Step 3 and step 4 are each one `# @section uninterruptible` function, so a cancel is held until
control is returned and until the routine is over. However the run ends, the agent gives back the
control and stops the routine that are still held before it closes the link (design 8.2.5). A crash
of the agent or the worker inside either section ends the job without returning control or stopping
the routine: the engine controller's own conditions (section 6.3) then end the control. While a
run goes on, the agent returns a control held past its time limit, counted from the first take,
and fails the job; the simulator counts the limit from the last take. Outside the sections a job can be resumed (design 5.1, ADR-513).

`crates/diag-frontend/tests/fictional_vehicle.rs` converts it for both variants, dry-runs the
successful path and each failure, and runs its requests against `sim-ecu`.
