# Reading the bridge from Home Assistant

The bridge's main outputs are `GET /metrics` (Prometheus) and `GET /api/v1/measurements`
(JSON). Home Assistant can read the JSON with its built-in
[RESTful integration](https://www.home-assistant.io/integrations/rest/): no add-on, no
Matter server, no Thread border router, no phone pairing. The bridge keeps the ALPSTUGA
commissioned and subscribed on its own Thread network; Home Assistant only polls HTTP.

(Home Assistant can also read an ALPSTUGA natively through its Matter integration. That
path needs HA's Matter server, a Thread border router and pairing from a phone. Use it
instead of the bridge, not alongside it.)

The YAML below targets **Home Assistant 2026.12** (checked against the schema of the
`rest` integration in 2026.12.3). It only uses keys the `rest` integration has accepted
for several years (`availability` on REST sensors, `state_class`, `unique_id`).

## What it gives you

| Entity | Device class | Unit | From the JSON |
|---|---|---|---|
| `sensor.alpstuga_co2` | `carbon_dioxide` | ppm | `measurements.co2.value` |
| `sensor.alpstuga_pm2_5` | `pm25` | µg/m³ | `measurements.pm25.value` |
| `sensor.alpstuga_temperature` | `temperature` | °C | `measurements.temperature.value` |
| `sensor.alpstuga_relative_humidity` | `humidity` | % | `measurements.relative_humidity.value` |
| `sensor.alpstuga_air_quality` | (none, text) | | `measurements.air_quality.label` |
| `binary_sensor.alpstuga_subscription` | `connectivity` | | `subscription.state == "established"` |

All four numeric sensors have `state_class: measurement`, so Home Assistant keeps
long-term statistics for them.

**A value that is not fresh shows as unavailable, never as an old number.** Each
sensor's `availability` template applies the same rule as `/metrics`. A value is shown
only when all of these hold:

- the bridge answered with JSON (if it does not answer at all, the `rest` integration
  marks every entity unavailable by itself);
- `warming_up` is false: no value is shown during the minute after a (re)subscription
  or a device restart, because the ALPSTUGA's first readings after a restart are off;
- the value is not `stale`: something confirmed it within the subscription's maximum
  interval plus 30 s;
- there is no `error`, and the value is not `null`;
- for CO₂ and PM2.5, the unit the device declares is the one the sensor states (`ppm`,
  `ug/m3`). Units are read from the device, never assumed. A device that reports
  another unit makes the sensor unavailable, not wrong.

The air quality sensor also needs a known level: 0 (`unknown`) shows as unavailable,
as `/metrics` leaves it out.

The binary sensor is on while the Matter subscription to the ALPSTUGA is established.
It stays available as long as the bridge answers, so it tells "the bridge is up but
lost the ALPSTUGA" (off) apart from "the bridge is down" (unavailable).

## The YAML

Paste it into `configuration.yaml` (or a file it includes), replace the address, then
restart Home Assistant (or reload the RESTful integration from Developer tools → YAML).

The address can be the bridge's IP address, or its DHCP host name `alpstuga-bridge` if
your router publishes DHCP names in its DNS (many home routers do, e.g. as
`alpstuga-bridge.home`). The bridge has no mDNS responder on Ethernet, so
`alpstuga-bridge.local` does not work.

```yaml
rest:
  - resource: http://alpstuga-bridge/api/v1/measurements
    scan_interval: 60
    timeout: 10
    sensor:
      - name: "ALPSTUGA CO2"
        unique_id: alpstuga_bridge_co2
        device_class: carbon_dioxide
        state_class: measurement
        unit_of_measurement: "ppm"
        value_template: "{{ value_json.measurements.co2.value }}"
        availability: >-
          {% set m = value_json.measurements.co2 if value_json is defined else none %}
          {{ m is not none and not value_json.warming_up and not m.stale
             and m.error is none and m.value is not none and m.unit == 'ppm' }}

      - name: "ALPSTUGA PM2.5"
        unique_id: alpstuga_bridge_pm25
        device_class: pm25
        state_class: measurement
        unit_of_measurement: "µg/m³"
        value_template: "{{ value_json.measurements.pm25.value }}"
        availability: >-
          {% set m = value_json.measurements.pm25 if value_json is defined else none %}
          {{ m is not none and not value_json.warming_up and not m.stale
             and m.error is none and m.value is not none and m.unit == 'ug/m3' }}

      - name: "ALPSTUGA temperature"
        unique_id: alpstuga_bridge_temperature
        device_class: temperature
        state_class: measurement
        unit_of_measurement: "°C"
        value_template: "{{ value_json.measurements.temperature.value }}"
        availability: >-
          {% set m = value_json.measurements.temperature if value_json is defined else none %}
          {{ m is not none and not value_json.warming_up and not m.stale
             and m.error is none and m.value is not none }}

      - name: "ALPSTUGA relative humidity"
        unique_id: alpstuga_bridge_relative_humidity
        device_class: humidity
        state_class: measurement
        unit_of_measurement: "%"
        value_template: "{{ value_json.measurements.relative_humidity.value }}"
        availability: >-
          {% set m = value_json.measurements.relative_humidity if value_json is defined else none %}
          {{ m is not none and not value_json.warming_up and not m.stale
             and m.error is none and m.value is not none }}

      - name: "ALPSTUGA air quality"
        unique_id: alpstuga_bridge_air_quality
        icon: mdi:air-filter
        value_template: "{{ value_json.measurements.air_quality.label }}"
        availability: >-
          {% set m = value_json.measurements.air_quality if value_json is defined else none %}
          {{ m is not none and not value_json.warming_up and not m.stale
             and m.error is none and m.value is not none and m.value != 0 }}

    binary_sensor:
      - name: "ALPSTUGA subscription"
        unique_id: alpstuga_bridge_subscription
        device_class: connectivity
        value_template: "{{ value_json.subscription.state == 'established' }}"
        availability: "{{ value_json is defined and value_json.subscription is defined }}"
```

## Notes

- **Air quality levels.** The JSON's `label` is the Matter `AirQualityEnum` value in the
  names Home Assistant's own Matter integration uses: 1 `good`, 2 `fair`, 3 `moderate`,
  4 `poor`, 5 `very_poor`, 6 `extremely_poor` (0 `unknown` is shown as unavailable).
  The sensor is a plain text sensor. The `rest` integration has no `options` key, which
  a `device_class: enum` sensor needs to list its states.
- **No device grouping.** The `rest` integration attaches no device to its entities
  (its schema has no device option), so the six entities stand alone. Group them with
  an area or a label in the UI; the `unique_id`s make them editable there.
- **Several bridges.** Give each block its own `unique_id`s and names (e.g. a room
  suffix).
- **Polling every 60 s is enough.** The ALPSTUGA reports about once a minute
  (temperature and CO₂ change every minute), and the bridge answers from memory in
  ~20 ms, so polling faster only repeats the same values.
- **What the bridge sends**: the full format of `/api/v1/measurements` is in the README
  ("Reading the measurements"). An example, read from a board on 2026-12-21:

  ```json
  {"subscription":{"state":"established","since_s":902,"subscription_id":855734581,"max_interval_s":180,"retries":0,"last_failure":null,"next_attempt_in_s":null,"last_report_age_s":1},"warming_up":false,"measurements":{"temperature":{"value":17.82,"unit":"celsius","age_s":1,"stale":false,"error":null},"relative_humidity":{"value":62.83,"unit":"percent","age_s":1,"stale":false,"error":null},"co2":{"value":528,"unit":"ppm","age_s":1,"stale":false,"error":null},"pm25":{"value":2,"unit":"ug/m3","age_s":1,"stale":false,"error":null},"air_quality":{"value":1,"label":"good","unit":null,"age_s":1,"stale":false,"error":null}}}
  ```

- **How this file was checked**: the YAML block is parsed with PyYAML, and every template
  is rendered with Jinja2 (Home Assistant's template engine, here without HA's extra
  filters, which none of these templates uses). The inputs were the board's real JSON
  above and variants of it: warming up, one value stale, a value in error, a null value,
  another CO₂ unit, air quality 0, the empty state with no device, and a body that is not
  JSON. It was not run inside a Home Assistant instance.
