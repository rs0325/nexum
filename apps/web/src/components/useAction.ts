import { useRef, useState } from "react";
import { formatUserErrorMessage } from "../errors/formatUserError";

/**
 * 非同期操作の実行中状態と直近のエラーを保持する。`failure` は投げられた値そのもの。成功時は `true` を返す。
 * 実行中の再呼び出しは同期的に弾き、`false` を返す。
 * `error` は `formatUserError` で内部値を除いた表示用文言で、種別を特定できない場合は `fallbackKey` の翻訳を使う。
 */
export function useAction(fallbackKey?: string) {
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
  const error = failure === null ? null : formatUserErrorMessage(failure, fallbackKey);
  return { run, pending, error, failure, clearError: () => setFailure(null) };
}
