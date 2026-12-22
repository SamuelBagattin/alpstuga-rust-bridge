# Grafana dashboard

`alpstuga-dashboard.json` shows the bridge's readings from Prometheus: current values
with thresholds, an hour-by-hour view of each quantity, and a timeline of the bridge's
state.

![The dashboard over half an hour of real data](../images/grafana-dashboard.png)

| Panel | Query | Thresholds |
|---|---|---|
| CO₂ | `alpstuga_co2_ppm` | 800 ppm (air the room), 1200 ppm (poor) |
| PM2.5 | `alpstuga_pm25_ugm3` | 15 µg/m³ (WHO 24-hour guideline), 35 µg/m³ |
| Temperature | `alpstuga_temperature_celsius` | colour only: below 18 °C, above 26 °C |
| Relative humidity | `alpstuga_relative_humidity_percent` | 30–60 % comfortable |
| Air quality | `alpstuga_air_quality` | the sensor's own index: Good … Extremely poor |
| Bridge | `alpstuga_up` | Up / Down |
| Bridge and sensor (timeline) | `up`, `alpstuga_subscription_established`, `alpstuga_up` | green up, red down, empty: no value |

Gaps are deliberate: the bridge exports only fresh values, so a stretch with no line
means the bridge was unreachable, the sensor was away, or values were held back during
the minute after a restart.

## Import

You need Grafana (11 or later; made with 13.4) and a Prometheus that scrapes the bridge
(see the main README).

1. In Grafana: **Dashboards → New → Import**.
2. Upload `alpstuga-dashboard.json` (or paste its content), then **Import**.
3. At the top of the dashboard, pick your Prometheus in **Data source** and your bridge
   in **Bridge** (the list comes from the `instance` label of `alpstuga_up`).

The dashboard has no data source or address built in: both are variables. To provision
it from files instead, point a dashboard provider at a directory that holds the JSON
(Grafana's documentation: *Provisioning → Dashboards*).
