import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { toAppError } from "@/platform/errors/AppError";
import type { ProfileInfo } from "./types";

export interface UseAwsProfilesResult {
  profiles: ProfileInfo[];
  loading: boolean;
  error?: string;
}

/**
 * Lists AWS profiles from `~/.aws/` while `enabled` is true (re-fetches each
 * time it flips to true). `onLoaded` fires with the fresh list so callers can
 * auto-select a default profile.
 */
export function useAwsProfiles(
  enabled: boolean,
  onLoaded?: (list: ProfileInfo[]) => void,
): UseAwsProfilesResult {
  const [profiles, setProfiles] = useState<ProfileInfo[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | undefined>(undefined);
  const onLoadedRef = useRef(onLoaded);
  onLoadedRef.current = onLoaded;

  useEffect(() => {
    if (!enabled) return;
    let cancelled = false;
    setLoading(true);
    setError(undefined);
    invoke<ProfileInfo[]>("dynamo_list_aws_profiles")
      .then((list) => {
        if (cancelled) return;
        setProfiles(list);
        onLoadedRef.current?.(list);
      })
      .catch((e: unknown) => {
        if (cancelled) return;
        setProfiles([]);
        setError(toAppError(e).message || "Could not list AWS profiles");
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [enabled]);

  return { profiles, loading, error };
}
