# Demo

A five-minute tour of a running bridge, for a talk, a video or a first check after
installing. Everything here is read-only: `GET` requests only, nothing changes on the
bridge or on the sensor.

## The script

Set the bridge's address once (`192.0.2.10` stands for yours; its DHCP name
`alpstuga-bridge` works too if your router publishes it):

```bash
BRIDGE=192.0.2.10
```

| Step | Command | What to point out |
|---|---|---|
| 1. The bridge is alive | `curl -s http://$BRIDGE/health \| python3 -m json.tool` | `link` 100 Mbit/s full duplex; `thread.role` `leader` on the bridge's own network; `time.synced`; `commissioning.case` `established` with node 2, the ALPSTUGA |
| 2. The readings, as JSON | `curl -s http://$BRIDGE/api/v1/measurements \| python3 -m json.tool` | `subscription.state` `established`; each value with its unit read from the device, its age (under a minute) and `stale: false` |
| 3. The readings, for Prometheus | `curl -s http://$BRIDGE/metrics` | `HELP`/`TYPE` lines; `alpstuga_up 1`; only fresh values |
| 4. Home Assistant | open the dashboard with the sensors of [home-assistant.md](home-assistant.md) | CO₂, PM2.5, temperature, humidity, air quality, and the "subscription" connectivity sensor |
| 5. It heals by itself (optional, needs a hand on the sensor) | unplug the ALPSTUGA for 30 s, plug it back, repeat step 2 every 30 s | `warming_up: true` for a minute after it comes back, then fresh values; the bridge never needed a restart |

`tools/demo.sh $BRIDGE` runs steps 1 to 3 in one go.

## A real transcript

Recorded from the development bridge with `tools/demo.sh` on 2026-12-21 (stage R6, build
`9d9981ab0b`, about 27 minutes after a boot, the ALPSTUGA subscribed). Addresses and
network identifiers were replaced with documentation values; nothing else was changed.

```console
$ curl -s http://192.0.2.10/health
{
    "status": "ok",
    "version": "0.1.0",
    "git": "9d9981ab0b",
    "stage": "R6",
    "uptime_s": 1616,
    "link": {
        "up": true,
        "speed_mbps": 100,
        "full_duplex": true,
        "transitions": 0
    },
    "mac": "7c:4f:ad:00:00:01",
    "ipv4": {
        "address": "192.0.2.10",
        "prefix_len": 24,
        "gateway": "192.0.2.1"
    },
    "ipv6": [
        "fe80::7e4f:adff:fe00:1/64",
        "2001:db8:1:2:7e4f:adff:fe00:1/64"
    ],
    "thread": {
        "role": "leader",
        "channel": 25,
        "pan_id": "0x1234",
        "ext_pan_id": "dead00beef00cafe",
        "network_name": "alpstuga-bridge",
        "dataset_fingerprint": "0f1e2d3c4b5a6978",
        "rloc16": "0x2000",
        "partition_id": 575034446,
        "srp_server": "running",
        "rcp": "openthread-esp32/7101770d-a98813b; esp32h2;  2026-12-14 13:33:52 UTC"
    },
    "pairing": {
        "stage": "idle",
        "attempts": 0,
        "failure": null,
        "vendor_id": null,
        "product_id": null,
        "discriminator": null,
        "att_mtu": null,
        "btp_segment": null,
        "btp_window": null,
        "scan_ms": null,
        "pase_ms": null,
        "pbkdf_ms": null,
        "spake_ms": null,
        "vendor_name": null
    },
    "time": {
        "synced": true,
        "unix": 1797889443
    },
    "commissioning": {
        "stage": "idle",
        "failure": null,
        "fabric": {
            "fabric_id": "0123456789ABCDEF",
            "compressed_fabric_id": "FEDCBA9876543210",
            "node_id": "0000000000000001",
            "fabric_index": 1
        },
        "device": {
            "node_id": "0000000000000002",
            "vendor_id": 4476,
            "product_id": 12289,
            "address": "fdde:ad00:beef:0:1234:5678:9abc:def0",
            "rloc16": null
        },
        "attestation": null,
        "case": "established",
        "case_sessions": 1,
        "attestation_ms": null,
        "join_ms": null,
        "case_ms": 4735,
        "case_cpu_ms": 561,
        "case_block_ms": 479
    }
}

$ curl -s http://192.0.2.10/api/v1/measurements
{
    "subscription": {
        "state": "established",
        "since_s": 1073,
        "subscription_id": 2438710638,
        "max_interval_s": 180,
        "retries": 0,
        "last_failure": "case_failed",
        "next_attempt_in_s": null,
        "last_report_age_s": 52
    },
    "warming_up": false,
    "measurements": {
        "temperature": {
            "value": 18.4,
            "unit": "celsius",
            "age_s": 52,
            "stale": false,
            "error": null
        },
        "relative_humidity": {
            "value": 63.45,
            "unit": "percent",
            "age_s": 52,
            "stale": false,
            "error": null
        },
        "co2": {
            "value": 627,
            "unit": "ppm",
            "age_s": 52,
            "stale": false,
            "error": null
        },
        "pm25": {
            "value": 2,
            "unit": "ug/m3",
            "age_s": 52,
            "stale": false,
            "error": null
        },
        "air_quality": {
            "value": 1,
            "label": "good",
            "unit": null,
            "age_s": 52,
            "stale": false,
            "error": null
        }
    }
}

$ curl -s http://192.0.2.10/metrics | grep -v '^#'
alpstuga_up 1
alpstuga_subscription_established 1
alpstuga_bridge_uptime_seconds 1619
alpstuga_temperature_celsius 18.4
alpstuga_relative_humidity_percent 63.45
alpstuga_co2_ppm 627
alpstuga_pm25_ugm3 2
alpstuga_air_quality 1
```

Things worth noticing:
- `subscription.last_failure` is `case_failed` although the subscription is established:
  it is the last failure since boot, kept for diagnosis. Here the first CASE rounds
  after the boot failed and a later one succeeded (`case_ms` 4735 in `/health`).
- `/metrics` and the JSON agree: same values, and `alpstuga_up 1` because the
  subscription is established and at least one value is fresh.
- `pairing` is `idle`: nothing is being commissioned; the device was commissioned once,
  earlier, and the bridge reconnected to it after the boot.

## Filming a commissioning

Commissioning needs a factory-reset ALPSTUGA (or a new one), so it cannot be replayed on
a bridge that already has its sensor. If you film one, these are the moments worth
having:

1. **The starting point**: the board on the desk, Ethernet and USB plugged in, `/health`
   on screen with `"commissioning": {"device": null}` and `subscription.state` `idle`.
2. **The setup code stays secret**: show `ls -l ~/.config/alpstuga-bridge/setup-code`
   (mode `-rw-------`), never its content. Do not film the QR code on the device.
3. **The command**: `tools/console.py … --step "pair mode=commission …"` starting, its
   log saying the code was sent "(not shown)".
4. **The gesture**: the short press on the ALPSTUGA's round button, in the same shot as
   the screen if possible.
5. **The log scrolling** (about 9 seconds): device found → PASE → `attestation: VERIFIED`
   with the IKEA PAA → NOC issued → the device JOINED our network → CASE ESTABLISHED →
   `the device is COMMISSIONED` → `subscribe: ESTABLISHED`.
6. **The payoff, one minute later** (the warm-up): `curl /metrics` with the readings, then
   the Home Assistant or Grafana dashboard filling in.
7. **Optional, robustness**: pull the bridge's power, plug it back, and show the
   subscription back about 6 seconds after the boot (5.5 s were measured), without
   touching the sensor.

Before publishing a capture or a video, run
`tools/console.py --check --secret-file ~/.config/alpstuga-bridge/setup-code <capture>`,
and blur IP addresses, MAC addresses and the QR code.
