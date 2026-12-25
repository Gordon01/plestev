# Recreate the Shower dashboard

The dashboard uses only built-in Home Assistant cards. Import the
[dashboard YAML](shower-dashboard.yaml) as a whole dashboard, not as a card.

1. Set up [Plestev MQTT Discovery](../README.md#home-assistant) and let the
   service publish discovery. Use simulation to test UI changes without
   operating the bench. Do not run simulation alongside the live service
   with the same installation ID or MQTT client ID.
1. In **Settings → Dashboards**, choose **Add dashboard → Create new
   dashboard**. Name it **Shower**, set the URL to `shower-control`, and
   add it to the sidebar if desired.
1. In **Settings → Devices & services → Entities**, filter by the discovered
   Shower device and check its entity IDs. The YAML uses this installation's
   existing IDs, including historical `shower_simulation` prefixes. On a
   different installation, replace every occurrence of each changed ID,
   including in Markdown templates, visibility conditions and action
   targets. Verify that the switch, numbers and reset button all belong to
   the intended outlet before using them.
1. Open the dedicated dashboard, choose **Edit dashboard**, then open the
   three-dot menu and choose **Raw configuration editor**. Replace its
   contents with the YAML, save, exit edit mode, and reload
   `/shower-control/shower`. This replaces that dashboard's views; do not
   paste it into your main dashboard.
1. Check that the controller state, target and measured readings, and
   system diagnostics render without missing entities. The dashboard
   shows Start when the controller is idle, the switch is off, sensors are
   available and no fault is latched. It shows Stop when the switch is on.
   Reset is for a latched fault with the switch off; it is not part of a
   normal start. Test controls in simulation first. For a live test, follow
   the [bench safety rules](bench.md#before-a-live-run).
