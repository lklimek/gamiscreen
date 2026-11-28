import { useEffect, useState } from "react";
import { getCalendar, saveCalendar } from "../api";
import type {
  CalendarMode,
  CalendarPlan,
  CalendarView,
  CalendarWindow,
} from "../generated/api-types";

import { ScheduleImport, weekdays as days, modeNames } from "./ScheduleImport";
const clock = (m: number) =>
  [Math.floor(m / 60), m % 60].map((n) => String(n).padStart(2, "0")).join(":");
const minute = (s: string) => Number(s.slice(0, 2)) * 60 + Number(s.slice(3));
const formatDay = (key: string) => days[Number(key) - 1] ?? key;
type Draft = {
  plan: CalendarPlan;
  window: CalendarWindow;
  original?: CalendarWindow;
};

function effectiveDay(windows: CalendarWindow[], date: string) {
  const weekday = String(new Date(date + "T12:00:00Z").getUTCDay() || 7);
  const applicable = windows.filter((w) => w.day === weekday || w.day === date);
  const boundaries = [
    ...new Set([0, 1440, ...applicable.flatMap((w) => [w.start, w.end])]),
  ].sort((a, b) => a - b);
  const result: {
    start: number;
    end: number;
    mode: CalendarMode;
    rule?: CalendarWindow;
  }[] = [];
  boundaries.slice(0, -1).forEach((start, i) => {
    const active = applicable.filter((w) => w.start <= start && start < w.end);
    const rule = active.find((w) => w.day === date) ?? active[0];
    const last = result[result.length - 1];
    if (last && last.rule === rule) last.end = boundaries[i + 1];
    else
      result.push({
        start,
        end: boundaries[i + 1],
        mode: rule?.mode ?? "blocked",
        rule,
      });
  });
  return result;
}

export function ChildCalendar({
  childId,
  editable,
}: {
  childId: string;
  editable: boolean;
}) {
  const [view, setView] = useState<CalendarView | null>(null);
  const [date, setDate] = useState("");
  const [draft, setDraft] = useState<Draft | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [loadError, setLoadError] = useState("");
  const [refresh, setRefresh] = useState(0);
  useEffect(() => {
    let alive = true,
      seq = 0;
    async function load() {
      const request = ++seq;
      try {
        const result = await getCalendar(childId);
        if (alive && seq === request) {
          setLoadError("");
          setView(result);
          setDate(
            (d) =>
              d ||
              new Intl.DateTimeFormat("sv-SE", {
                timeZone: result.timezone,
              }).format(new Date()),
          );
        }
      } catch (e) {
        if (alive && seq === request) setLoadError(String(e));
      }
    }
    void load();
    const timer = setInterval(load, 60_000);
    const changed = (e: Event) => {
      if ((e as CustomEvent).detail?.child_id === childId) void load();
    };
    window.addEventListener("gamiscreen:remaining-updated", changed);
    return () => {
      alive = false;
      clearInterval(timer);
      window.removeEventListener("gamiscreen:remaining-updated", changed);
    };
  }, [childId, refresh]);
  function edit(rule?: CalendarWindow, start = 960, end = 1020) {
    if (!view) return;
    setError("");
    setNotice("");
    setDraft({
      plan: view.plan,
      original: rule,
      window: rule ? { ...rule } : { day: date, start, end, mode: "free" },
    });
  }
  function field(values: Partial<CalendarWindow>) {
    setDraft((d) => (d ? { ...d, window: { ...d.window, ...values } } : null));
  }
  async function save(remove = false) {
    if (!draft) return;
    let windows = draft.plan.windows.filter((w) => w !== draft.original);
    if (!remove) {
      const next = draft.window;
      if (next.start >= next.end) {
        setError("The end must follow the start.");
        return;
      }
      windows = windows.flatMap((w) => {
        if (w.day !== next.day || w.end <= next.start || w.start >= next.end)
          return [w];
        const kept: CalendarWindow[] = [];
        if (w.start < next.start) kept.push({ ...w, end: next.start });
        if (w.end > next.end) kept.push({ ...w, start: next.end });
        return kept;
      });
      windows.push(next);
    }
    setBusy(true);
    setError("");
    try {
      await saveCalendar(childId, { revision: draft.plan.revision, windows });
      setDraft(null);
      setNotice("Schedule saved.");
      setRefresh((n) => n + 1);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }
  const segments = view && date ? effectiveDay(view.plan.windows, date) : [];
  return (
    <section className="calendar card" aria-label="Screen time schedule">
      {view && (
        <div className="calendar-summary">
          <div>
            <small>Current access</small>
            <strong>
              {view.mode === "earned" && !view.allowed
                ? "Out of earned time"
                : modeNames[view.mode]}
            </strong>
          </div>
          <div>
            <small>Reward credit</small>
            <strong>{view.credit_minutes} min</strong>
          </div>
          <div>
            <small>Screen time today</small>
            <strong>{view.today_minutes} min</strong>
          </div>
        </div>
      )}
      {view && (
        <p className="calendar-breakdown">
          {view.today_free} min free · {view.today_earned} min earned ·{" "}
          {view.today_blocked} min during blocks · {view.today_charged} min
          charged
          {view.today_minutes >
            view.today_free + view.today_earned + view.today_blocked &&
            " · Includes pre-calendar activity"}
        </p>
      )}
      <div className="calendar-heading">
        <div>
          <h3>Daily schedule</h3>
          <small>{view?.timezone}</small>
        </div>
        {view && (
          <label>
            Show date
            <input
              type="date"
              value={date}
              required
              onChange={(e) => {
                if (e.target.value) setDate(e.target.value);
              }}
            />
          </label>
        )}
      </div>
      {!view && !loadError && <p role="status">Loading schedule…</p>}
      <div className="calendar-band" aria-hidden="true">
        {segments.map((s) => (
          <i
            key={s.start}
            className={s.mode}
            style={{ flexGrow: s.end - s.start }}
          />
        ))}
      </div>
      {segments.map((s) => (
        <div key={s.start} className={"calendar-slot " + s.mode}>
          <span>
            {clock(s.start)} – {clock(s.end)}
          </span>
          <b>{modeNames[s.mode]}</b>
          <small>
            {s.rule
              ? s.rule.day === date
                ? "This date"
                : "Weekly"
              : "Default"}
          </small>
          {editable && !draft && (
            <button
              className="outline"
              onClick={() => edit(s.rule, s.start, s.end)}
            >
              {s.rule ? "Edit" : "Set hours"}
            </button>
          )}
        </div>
      ))}
      {editable && view && !draft && (
        <button onClick={() => edit()}>Add time window</button>
      )}
      {draft && (
        <form
          className="calendar-editor"
          onSubmit={(e) => {
            e.preventDefault();
            void save();
          }}
        >
          <fieldset disabled={busy}>
            <legend>
              {draft.original ? "Edit time window" : "New time window"}
            </legend>
            <label>
              Applies to
              <select
                value={draft.window.day}
                onChange={(e) => field({ day: e.target.value })}
              >
                <option
                  value={draft.window.day.length > 1 ? draft.window.day : date}
                >
                  Only {draft.window.day.length > 1 ? draft.window.day : date}
                </option>
                {days.map((d, i) => (
                  <option key={d} value={String(i + 1)}>
                    Every {d}
                  </option>
                ))}
              </select>
            </label>
            <div className="calendar-times">
              <label>
                From
                <input
                  type="time"
                  required
                  value={clock(draft.window.start)}
                  onChange={(e) => {
                    if (e.target.value)
                      field({ start: minute(e.target.value) });
                  }}
                />
              </label>
              <label>
                Until (midnight ends day)
                <input
                  type="time"
                  required
                  value={clock(draft.window.end % 1440)}
                  onChange={(e) => {
                    if (e.target.value)
                      field({ end: minute(e.target.value) || 1440 });
                  }}
                />
              </label>
            </div>
            <label>
              Access
              <select
                value={draft.window.mode}
                onChange={(e) =>
                  field({ mode: e.target.value as CalendarMode })
                }
              >
                {Object.entries(modeNames).map(([key, label]) => (
                  <option key={key} value={key}>
                    {label}
                  </option>
                ))}
              </select>
            </label>
            <p>
              The selected hours replace overlapping windows on the same weekly
              day or date.
            </p>
            <div className="calendar-actions">
              <button>Save</button>
              <button
                type="button"
                className="secondary"
                onClick={() => {
                  setDraft(null);
                  setError("");
                  setRefresh((n) => n + 1);
                }}
              >
                Cancel
              </button>
              {draft.original && (
                <button
                  type="button"
                  className="outline"
                  onClick={() => void save(true)}
                >
                  Remove {formatDay(draft.original.day)} window
                </button>
              )}
            </div>
          </fieldset>
        </form>
      )}
      {editable && view && !draft && (
        <ScheduleImport
          childId={childId}
          plan={view.plan}
          saved={() => {
            setNotice("Imported schedule saved.");
            setRefresh((n) => n + 1);
          }}
        />
      )}
      {loadError && <p role="alert">{loadError}</p>}
      {error && <p role="alert">{error}</p>}
      {notice && <p role="status">{notice}</p>}
    </section>
  );
}
