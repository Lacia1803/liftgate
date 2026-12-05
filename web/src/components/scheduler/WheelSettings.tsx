import type * as React from "react";
import { useEffect, useState } from "react";
import { Button, Field, Segmented } from "@/components/ui";
import { Modal } from "@/components/ui/dialog";
import { errorMessage } from "@/lib/api";
import { useI18n } from "@/lib/i18n";
import type { Edit, Geometry } from "@/types/scheduler";

const SLOTS = ["32", "64", "128", "256"] as const;
const WORKERS = ["1", "2", "3", "4", "5", "6", "7", "8"] as const;

/** Tick length, first-level slots and the worker limit. */
export function WheelSettings({
  open,
  onOpenChange,
  geometry,
  onSave,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  geometry: Geometry;
  onSave: (edit: Edit) => Promise<void>;
}): React.JSX.Element {
  const { m } = useI18n();
  const t = m.scheduler.settings;
  const [tick, setTick] = useState("");
  const [slots, setSlots] = useState<(typeof SLOTS)[number]>("64");
  const [workers, setWorkers] = useState<(typeof WORKERS)[number]>("3");
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  useEffect(() => {
    if (!open) return;
    setTick(String(geometry.tick_ms));
    setSlots((SLOTS.find((s) => s === String(geometry.slots)) ?? "64"));
    setWorkers((WORKERS.find((w) => w === String(geometry.concurrency)) ?? "3"));
    setError("");
  }, [open, geometry.tick_ms, geometry.slots, geometry.concurrency]);
  const tickMs = Number(tick);
  const valid = Number.isInteger(tickMs) && tickMs >= 250 && tickMs <= 5000;
  const submit = async () => {
    setSaving(true);
    setError("");
    try {
      await onSave({ type: "wheel", tick_ms: tickMs, slots: Number(slots), concurrency: Number(workers) });
      onOpenChange(false);
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setSaving(false);
    }
  };
  return (
    <Modal open={open} onOpenChange={(next) => !saving && onOpenChange(next)} title={t.title} description={t.description}>
      <form
        className="flex flex-col gap-4"
        onSubmit={(e) => {
          e.preventDefault();
          if (valid) void submit();
        }}
      >
        <Field label={t.tick} hint={t.tickHint} htmlFor="scheduler-tick">
          <input
            id="scheduler-tick"
            className="lg-input lg-num w-full"
            type="number"
            inputMode="numeric"
            min={250}
            max={5000}
            value={tick}
            onChange={(e) => setTick(e.target.value)}
          />
        </Field>
        <div>
          <span className="lg-label">{t.slots}</span>
          <Segmented value={slots} onChange={setSlots} ariaLabel={t.slots} options={SLOTS.map((value) => ({ value, label: value }))} />
        </div>
        <div>
          <span className="lg-label">{t.concurrency}</span>
          <Segmented
            value={workers}
            onChange={setWorkers}
            ariaLabel={t.concurrency}
            options={WORKERS.map((value) => ({ value, label: value }))}
          />
        </div>
        {error && (
          <p className="m-0 text-[12px] text-err" role="alert">
            {error}
          </p>
        )}
        <div className="flex justify-end gap-2">
          <Button variant="ghost" disabled={saving} onClick={() => onOpenChange(false)}>
            {m.common.cancel}
          </Button>
          <Button type="submit" variant="primary" disabled={saving || !valid}>
            {m.common.save}
          </Button>
        </div>
      </form>
    </Modal>
  );
}
