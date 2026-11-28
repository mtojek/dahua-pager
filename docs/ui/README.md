# LCD views

The Mac app renders the same 480 × 320 LCD layout planned for the ILI9488 on
the ESP32-S3. Its case and physical controls are drawn outside the LCD. The
case shows two LEDs between the red button and LCD: red for ARMED, green on
during local file reads and writes.

## Standby

The header shows the mode, NVR status and time. The body lists the four latest
events as date, camera and event type. Red sleeps the display; blue cycles
ARMED → MUTED → DISARMED. An alarm wakes a sleeping display.

## Alarm

Shows the NVR snapshot with the detected rectangle for new alarms in ARMED
mode. In MUTED, detections are recorded without sound or opening this screen.
The image is requested after detection, so it may not be the exact frame that
caused the event. ACK acknowledges all alarms received so far; the screen stays
open until Back.

## History

Shows the saved NVR snapshot and a `HISTORY (n/total)` counter. Prev/Next
browse records; Back returns. Snapshots retain any caption supplied by the NVR.
The Standby list shows metadata for the latest four records without images.

## Settings and Area Settings

Settings opens Area Settings and Schedule. The camera list refreshes when
entering Area Settings. Selecting a camera opens its snapshot with a 32 × 20
grid; selected cells are translucent red. Save writes all camera masks to the
configuration. Schedule controls daily Auto-arm and Auto-disarm transitions.

## Controls

Green and yellow buttons below the LCD are Prev/Next where available. Red and
blue buttons on the right perform the current view's actions, such as Back, ACK
or Save. Their captions are shown in the desktop case and LCD legend.

Human and vehicle detections are accepted only when their rectangles intersect
the saved area mask. The ESP32-S3 firmware renders these shared views and
implements the pager interactions. Schedule time is initialized from the NVR;
see [schedule.md](schedule.md) for controls and transition rules.
