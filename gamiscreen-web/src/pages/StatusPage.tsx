import { useEffect, useState } from "react";
import { getCalendar, listChildren } from "../api";
import type { CalendarView, ChildDto } from "../generated/api-types";
import { modeNames } from "../components/ScheduleImport";

export function StatusPage() {
  const [rows, setRows] = useState<{ child: ChildDto; status: CalendarView }[]>(
    [],
  );
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    let alive = true,
      sequence = 0;
    async function load() {
      const id = ++sequence;
      try {
        const children = await listChildren();
        const next = await Promise.all(
          children.map(async (child) => ({
            child,
            status: await getCalendar(child.id),
          })),
        );
        if (alive && id === sequence) {
          setRows(next);
          setError("");
        }
      } catch (e) {
        if (alive && id === sequence) setError(String(e));
      } finally {
        if (alive && id === sequence) setLoading(false);
      }
    }
    void load();
    const timer = setInterval(load, 60000);
    const changed = async (event: Event) => {
      const childId = (event as CustomEvent).detail?.child_id;
      if (!childId) return;
      try {
        const status = await getCalendar(childId);
        if (alive)
          setRows((old) =>
            old.map((row) =>
              row.child.id === childId ? { ...row, status } : row,
            ),
          );
      } catch (e) {
        if (alive) setError(String(e));
      }
    };
    window.addEventListener("gamiscreen:remaining-updated", changed);
    return () => {
      alive = false;
      clearInterval(timer);
      window.removeEventListener("gamiscreen:remaining-updated", changed);
    };
  }, []);
  return (
    <section>
      <h2 className="family-title">Family schedules</h2>
      {error && <p role="alert">{error}</p>}
      {loading && <p role="status">Loading schedules…</p>}
      {!loading && !error && !rows.length && <p>No children configured.</p>}
      <div className="family-grid">
        {rows.map(({ child, status }) => (
          <article key={child.id}>
            <h3>{child.display_name}</h3>
            <p className={"calendar-slot " + status.mode}>
              {status.mode === "earned" && !status.allowed
                ? "Out of earned time"
                : modeNames[status.mode]}
            </p>
            <p>
              {status.today_minutes} min used today · {status.credit_minutes}{" "}
              min in rewards
            </p>
            <a href={`#child/${encodeURIComponent(child.id)}`}>
              Open schedule →
            </a>
          </article>
        ))}
      </div>
    </section>
  );
}
