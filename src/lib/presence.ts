import { useQuery } from "@tanstack/react-query";
import { ipc, toAppError } from "@/lib/ipc";
import { queryClient } from "@/lib/queryClient";
import { useToasts } from "@/stores/toasts";

/**
 * Where each of these downloaded files stands, in the same order: still where
 * Siphon saved it, gone, or out of reach. Asked again each time a screen that
 * shows them opens, so a file deleted meanwhile is never taken as there.
 * `focus` asks again when Siphon comes back to the front too, as after
 * deleting a file in Explorer.
 */
export function useFilePresence(paths: string[], { enabled = true, focus = false } = {}) {
  return useQuery({
    queryKey: ["file-presence", paths],
    queryFn: () => ipc.filePresence(paths),
    enabled: enabled && paths.length > 0,
    staleTime: 0,
    refetchOnWindowFocus: focus,
  });
}

/**
 * Opens a downloaded file, or shows it in its folder. When it isn't there
 * any more, a toast says why, and every list that shows files looks again,
 * so the row that offered it says it's missing.
 */
export function openDownloaded(path: string, how: "open" | "reveal" = "open") {
  const run = how === "open" ? ipc.openFile(path) : ipc.revealFile(path);
  void run.catch((raw: unknown) => {
    const error = toAppError(raw);
    useToasts.getState().show({
      id: "open-downloaded",
      title: how === "open" ? "Couldn't open the file" : "Couldn't show the file",
      description: error.message,
    });
    void queryClient.invalidateQueries({ queryKey: ["file-presence"] });
  });
}
