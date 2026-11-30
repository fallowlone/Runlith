import { useCallback, useEffect, useState } from "react";
import type { UiError } from "./bindings/UiError";
import { inTauri, toUiError, type Loaded, type Source } from "./api";

export type Resource<T> =
  | { status: "loading" }
  | { status: "ok"; data: T; source: Source }
  | { status: "error"; error: UiError };

/**
 * Loads one value and re-runs when `key` changes. Stale responses from an
 * earlier key are dropped, so fast navigation never shows the wrong data.
 */
export function useResource<T>(load: () => Promise<Loaded<T>>, key: string): [Resource<T>, () => void] {
  const [state, setState] = useState<Resource<T>>({ status: "loading" });
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    let current = true;
    let timer: number | undefined;
    setState({ status: "loading" });
    const refresh = (): void => {
      load().then(
        (loaded) => current && setState({ status: "ok", data: loaded.data, source: loaded.source }),
        (error: unknown) => current && setState({ status: "error", error: toUiError(error) }),
      ).then(() => {
        // Wait for settlement so slow requests never overlap or starve their own results.
        if (current && inTauri) timer = window.setTimeout(refresh, 5000);
      });
    };
    refresh();
    return () => {
      current = false;
      window.clearTimeout(timer);
    };
    // `load` is recreated each render; `key` captures what it depends on.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, attempt]);

  const reload = useCallback(() => setAttempt((value) => value + 1), []);
  return [state, reload];
}
