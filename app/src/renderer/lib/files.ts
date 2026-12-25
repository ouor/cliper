// Opening files and folders in Explorer / the default player. A file that was moved or deleted is
// reported instead of nothing happening (JB-23).
import { toast } from "@/state/app";

async function tell(path: string, opened: Promise<boolean>) {
  if (!(await opened)) toast(`열 수 없어요. 옮기거나 지웠거나 아직 만들지 않은 것 같아요.\n${path}`, { kind: "warn" });
}
export const openPath = (path: string) => tell(path, window.cliper.openPath(path));
export const showItem = (path: string) => tell(path, window.cliper.showItem(path));
