# Child calendars

Open **Family schedules**, select a child, then choose the date to preview. Times use the family timezone displayed above the plan.

| Window | Access | Cost |
| --- | --- | --- |
| Blocked | The agent locks the session. | Zero |
| Earned time | Available with reward credit, including the current minute if already paid. | Up to one credit minute per observed child-minute |
| Free time | Available throughout the window with any balance. | Zero |

Use **Add time window**, choose **Every Monday** (or another weekday) or **Only** the selected date, set the start and end, then save. Date-specific windows override recurring windows only within their hours. The end is exclusive. Midnight in the end field means the end of the selected day. Split an overnight period across two days. Use **Edit** to change or remove the underlying rule. Removing an exception reveals the weekly rule. Saving a window in the editor replaces the covered hours at the same level. Import rejects overlaps within one level.

## File import

Open **Import schedule** in the child's calendar and download the example. Select a JSON file, review its windows and choose **Replace schedule**. This replaces only that child's weekly rules and exceptions. Cancel leaves the existing plan in place. An empty list blocks every hour. Dates and times are interpreted in the family timezone. When another parent has edited the plan since your preview, reload it and review the import again.

```json
{
  "version": 1,
  "windows": [
    {"day":"Monday","from":"15:00","until":"17:00","mode":"free"},
    {"day":"Monday","from":"17:00","until":"19:00","mode":"earned"},
    {"day":"2026-12-21","from":"16:00","until":"17:00","mode":"blocked"}
  ]
}
```

Use full English weekday names or ISO dates, 24-hour HH:MM times and the three mode names above. Use 24:00 only as an end time. Maximum size is 256 KiB and 512 windows. The file contains no child identifiers, credentials or reward balances.

## Accounting and deployment

The daily breakdown shows free, earned, blocked and charged minutes. The first report for a child and UTC minute fixes its classification. Two devices reporting that minute produce one minute of screen time. The usage chart includes observed time in blocked windows while a lock is taking effect. A locked session contributes no new observation. Screen time approximates unlocked session time at one-minute resolution. Unused reward credit carries over. Late reports use the calendar applicable at observation and settle against the credit available when processed.

The SQLite migration preserves existing users' data, reward balances, observations and task records. All children initially have an empty, blocked calendar. Before upgrading, back up the DB and configuration, prepare the family plans, and schedule a time when the computers can be briefly locked. Start the upgraded server and import each plan with the parent account. Use the updated native agents for boundary-aligned checks. To roll back, restore the saved database and matching binaries together.

## API

Within the existing family route, GET `children/{id}/calendar` returns the schedule, timezone, current mode, access decision, reward credit and today's usage. Parents may read all children and write a plan using PUT. Children may read their own. PUT takes the revision returned by GET and the full windows array. The API uses weekday keys 1 through 7 (Monday first) or ISO dates and integer minutes since midnight. HTTP 409 means a concurrent write superseded the revision. The import file uses human-readable weekday names and times, and the editor translates it to this API.

Without an initial decision, an unreachable server keeps access closed. If the agent cannot observe whether the session is locked, it locks until it can measure again. Agents retain expired offline observations in the local log. The server accepts the preceding seven days. A legacy task with a negative reward must be edited to a positive amount before approval. Parents can still make manual corrections to the reward balance.

Current agents use the server clock for subsequent observations and refresh it after the server rejects a timestamp. For older clients that require whole-batch acknowledgement, the server stores observations up to five minutes ahead under their original timestamps and settles them when due. Heartbeats can acknowledge a partial batch when a device clock runs ahead. The client keeps deferred minutes until the server can classify them and uploads pending observations even while the screen is locked.
