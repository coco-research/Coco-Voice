import type { TFunction } from "i18next";
import type { DownloadFailureCause } from "@/bindings";

export function formatDownloadFailure(
  cause: DownloadFailureCause,
  t: TFunction,
): string {
  switch (cause) {
    case "network":
      return t(
        "v022.models.downloadFailedNetwork",
        "Download failed: check your connection.",
      );
    case "disk_space":
      return t(
        "v022.models.downloadFailedDiskSpace",
        "Download failed: not enough free disk space.",
      );
    case "checksum":
      return t(
        "v022.models.downloadFailedChecksum",
        "Download failed: file check did not match.",
      );
    default:
      return t("v022.models.downloadFailedOther", "Download failed.");
  }
}
