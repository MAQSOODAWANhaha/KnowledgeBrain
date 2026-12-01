import { useCallback, useEffect, useRef, useState } from "react";
import { tenderApi, type WorkbenchView } from "../api/workbench";
import type { AuthoringStep } from "../authoring/routes";

export function useWorkbenchSnapshot(projectId: string, step: AuthoringStep) {
  const [view, setView] = useState<WorkbenchView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [retry, setRetry] = useState(0);
  const [fileCatalog, setFileCatalog] = useState<Pick<WorkbenchView, "project" | "documents"> | null>(null);
  const mounted = useRef(true);
  const readRequest = useRef(0);
  const invalidate = useCallback(() => { readRequest.current++; }, []);
  const workbenchStamp = useRef<string | undefined>(undefined);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  const reload = useCallback(async (signal?: AbortSignal) => {
    const request = ++readRequest.current;
    const isCurrent = () => !signal?.aborted && mounted.current && request === readRequest.current;
    try {
      const result = signal && workbenchStamp.current
        ? await tenderApi.pollWorkbench(projectId, workbenchStamp.current, signal)
        : await tenderApi.workbench(projectId, signal);
      if (!isCurrent()) return;
      if (!result) return;
      workbenchStamp.current = result.stamp;
      setView(result); setFileCatalog(null); setError(null);
    } catch (ex) {
      if (!isCurrent()) return;
      workbenchStamp.current = undefined;
      if (step === "files") {
        try {
          const [project, documents] = await Promise.all([tenderApi.getProject(projectId, signal), tenderApi.documents(projectId, signal)]);
          if (isCurrent()) setFileCatalog({ project, documents });
        } catch {
          if (isCurrent()) setFileCatalog(null);
        }
      }
      if (isCurrent()) setError(ex instanceof Error ? ex.message : "工作台读取失败，请重试。");
    }
  }, [projectId, step]);
  useEffect(() => {
    const abort = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    const read = async () => { await reload(abort.signal); if (!abort.signal.aborted) timer = setTimeout(() => void read(), 5000); };
    void read();
    return () => { abort.abort(); clearTimeout(timer); };
  }, [reload, retry]);

  function retryRead() {
    workbenchStamp.current = undefined;
    setRetry(value => value + 1);
  }
  return { view, fileCatalog, error, reload, retryRead, invalidate };
}
