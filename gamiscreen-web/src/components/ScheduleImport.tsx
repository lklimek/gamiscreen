import { getNativeBridge } from "../nativeBridge";
import { useState } from "react";
import type {
  CalendarMode,
  CalendarPlan,
  CalendarWindow,
} from "../generated/api-types";
import { saveCalendar } from "../api";

export const weekdays = [
  "Monday",
  "Tuesday",
  "Wednesday",
  "Thursday",
  "Friday",
  "Saturday",
  "Sunday",
];
export const modeNames: Record<CalendarMode, string> = {
  blocked: "Blocked",
  earned: "Earned time",
  free: "Free time",
};

function parseTime(value: unknown, end: boolean) {
  if (end && value === "24:00") return 1440;
  if (typeof value !== "string" || !/^([01]\d|2[0-3]):[0-5]\d$/.test(value))
    throw new Error("Use HH:MM for times.");
  return Number(value.slice(0, 2)) * 60 + Number(value.slice(3));
}

function parseDay(value: unknown) {
  if (typeof value === "string") {
    const weekday = weekdays.indexOf(value);
    if (weekday >= 0) return String(weekday + 1);
    if (/^\d{4}-\d\d-\d\d$/.test(value)) {
      const utc = new Date(value + "T00:00:00Z");
      if (
        Number.isFinite(utc.getTime()) &&
        utc.toISOString().slice(0, 10) === value
      )
        return value;
    }
  }
  throw new Error("Use a weekday name or a YYYY-MM-DD date.");
}

function parseFile(source: string): CalendarWindow[] {
  let file;
  try {
    file = JSON.parse(source);
  } catch {
    throw new Error(
      "Invalid JSON. Check the file against the example schedule.",
    );
  }
  if (
    file?.version !== 1 ||
    !Array.isArray(file.windows) ||
    file.windows.length > 512
  )
    throw new Error(
      "Expected version 1 and a windows array with up to 512 entries.",
    );
  const result: CalendarWindow[] = [];
  for (const [index, row] of file.windows.entries()) {
    try {
      const day = parseDay(row?.day);
      const start = parseTime(row.from, false),
        end = parseTime(row.until, true);
      if (
        !Object.prototype.hasOwnProperty.call(modeNames, row.mode) ||
        typeof row.mode !== "string"
      )
        throw new Error("Choose blocked, earned or free.");
      if (start >= end) throw new Error("The end must follow the start.");
      if (result.some((w) => w.day === day && w.start < end && start < w.end))
        throw new Error("Overlaps another window on this day.");
      result.push({ day, start, end, mode: row.mode as CalendarMode });
    } catch (e) {
      throw new Error(
        `Window ${index + 1}: ${e instanceof Error ? e.message : String(e)}`,
      );
    }
  }
  return result;
}

export function ScheduleImport({
  childId,
  plan,
  saved,
}: {
  childId: string;
  plan: CalendarPlan;
  saved: () => void;
}) {
  const [preview, setPreview] = useState<CalendarPlan | null>(null),
    [error, setError] = useState(""),
    [busy, setBusy] = useState(false);
  const [example, setExample] = useState("");
  const [exampleError, setExampleError] = useState("");
  async function showExample() {
    setExampleError("");
    try {
      const response = await fetch("./example-schedule.json");
      if (!response.ok) throw new Error("Could not load the example file.");
      setExample(await response.text());
    } catch (e) {
      setExampleError(String(e));
    }
  }
  async function read(file: File) {
    setPreview(null);
    setError("");
    setBusy(true);
    try {
      if (file.size > 256 * 1024) throw new Error("The file exceeds 256 KiB.");
      setPreview({
        revision: plan.revision,
        windows: parseFile(await file.text()),
      });
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }
  async function apply() {
    if (!preview) return;
    setBusy(true);
    setError("");
    try {
      await saveCalendar(childId, preview);
      setPreview(null);
      saved();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }
  const clock = (m: number) =>
    String(Math.floor(m / 60)).padStart(2, "0") +
    ":" +
    String(m % 60).padStart(2, "0");
  return (
    <details>
      <summary>Import schedule</summary>
      {!getNativeBridge() && (
        <p>
          <a href="./example-schedule.json" download>
            Download example JSON
          </a>
        </p>
      )}
      <details
        onToggle={(e) => {
          if (e.currentTarget.open && !example) void showExample();
        }}
      >
        <summary>View example JSON</summary>
        {exampleError && <p role="alert">{exampleError}</p>}
        <pre>{example}</pre>
      </details>
      <label>
        Schedule file
        <input
          type="file"
          accept=".json,application/json"
          disabled={busy}
          onChange={(e) => {
            const file = e.target.files?.[0];
            e.target.value = "";
            if (file) void read(file);
          }}
        />
      </label>
      {preview && (
        <>
          <p>
            Replace this child’s entire schedule with {preview.windows.length}{" "}
            windows. All other hours will be blocked.
          </p>
          <ul>
            {preview.windows.map((w) => (
              <li key={w.day + "-" + w.start}>
                {weekdays[Number(w.day) - 1] ?? w.day} · {clock(w.start)}–
                {clock(w.end)} · {modeNames[w.mode]}
              </li>
            ))}
          </ul>
          <div className="calendar-actions">
            <button disabled={busy} onClick={apply}>
              Replace schedule
            </button>
            <button
              className="secondary"
              disabled={busy}
              onClick={() => setPreview(null)}
            >
              Cancel import
            </button>
          </div>
        </>
      )}
      {error && <p role="alert">{error}</p>}
    </details>
  );
}
