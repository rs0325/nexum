import { useRef, useState } from "react";

/**
 * 非同期操作の実行中状態と直近のエラーを保持する。`failure` は投げられた値そのもの。成功時は `true` を返す。
 * 実行中の再呼び出しは同期的に弾き、`false` を返す。
 */
export function useAction() {
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<unknown>(null);
  const running = useRef(false);
  const run = async (action: () => Promise<unknown>): Promise<boolean> => {
    if (running.current) return false;
    running.current = true;
    setPending(true);
    setFailure(null);
    try {
      await action();
      return true;
    } catch (err) {
      setFailure(err);
      return false;
    } finally {
      running.current = false;
      setPending(false);
    }
  };
  const error = failure === null ? null : failure instanceof Error ? failure.message : String(failure);
  return { run, pending, error, failure, clearError: () => setFailure(null) };
}
