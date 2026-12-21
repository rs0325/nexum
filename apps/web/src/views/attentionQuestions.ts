import type { AttentionItem } from "@nexum/rpc-types";

type Choice = { label: string; description?: string | null };
export type Question = { question: string; options: Choice[]; multi: boolean };

// 一括送信が必要な質問だけを返す。通常の単一選択は option_id で解決する。
export function formQuestions(item: AttentionItem): Question[] | null {
  if (item.kind !== "clarification_question" || !item.payload_json) return null;
  try {
    const payload = JSON.parse(item.payload_json);
    if (Array.isArray(payload?.questions)) {
      const questions: Question[] = payload.questions.map((q: any) => ({
        question: q.question,
        options: (q.options ?? []).map((o: Choice | string) => typeof o === "string" ? { label: o } : o),
        multi: q.is_multi_select === true,
      }));
      if (!questions.every(q => typeof q.question === "string" && q.options.every(o => typeof o?.label === "string"))) return null;
      return questions.length > 1 || questions[0]?.multi ? questions : null;
    }
    const raw = payload?.question;
    if (payload?.is_multi_select === true || raw?.multiSelect === true) {
      return [{ question: typeof raw === "string" ? raw : raw?.question ?? item.title, options: item.options, multi: true }];
    }
  } catch {
    return null;
  }
  return null;
}
