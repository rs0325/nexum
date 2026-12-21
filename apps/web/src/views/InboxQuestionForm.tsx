import { useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import type { Question } from "./attentionQuestions";

const singleLine = (text: string) => text.replace(/[\r\n]+/g, " ");

export function InboxQuestionForm({ questions, pending, onSubmit, renderDescription }: {
  questions: Question[];
  pending: boolean;
  onSubmit: (text: string) => void;
  renderDescription: (text: string) => ReactNode;
}) {
  const { t, i18n } = useTranslation();
  const en = i18n.resolvedLanguage === "en";
  const [responses, setResponses] = useState(() => questions.map(() => ({ selected: [] as number[], other: "" })));
  const answers = responses.map(({ selected, other }, i) => [
    ...selected.map(index => singleLine(questions[i].options[index].label).trim()),
    other.trim(),
  ].filter(Boolean));
  const ready = !pending && answers.every(answer => answer.length > 0);
  return (
    <form className="inbox-questions" onSubmit={event => {
      event.preventDefault();
      if (!ready) return;
      onSubmit(questions.length === 1 ? answers[0].join("\n") : questions.map((q, i) =>
        `${i + 1}. ${q.question}\n回答: ${answers[i].join(", ")}`
      ).join("\n"));
    }}>
      {questions.map((q, i) => {
        const { selected, other } = responses[i];
        const update = (indices: number[], text: string) =>
          setResponses(responses.map((r, j) => i === j ? { selected: indices, other: text } : r));
        const changeOther = (text: string) => update(q.multi ? selected : [], singleLine(text));
        return (
          <fieldset key={i} disabled={pending}>
            <legend>{q.question} {q.multi && (en ? "(Select all that apply)" : "（複数選択可）")}</legend>
            {q.options.map((option, j) => {
              const { label, description } = option;
              return (
                <label key={j} className="inbox-choice" data-decision="neutral">
                  <input type={q.multi ? "checkbox" : "radio"} name={`question-${i}`} checked={selected.includes(j)}
                    onChange={event => {
                      if (!q.multi) update([j], "");
                      else update(event.target.checked ? [...selected, j] : selected.filter(n => n !== j), other);
                    }} />
                  <span>
                    <strong>{label}</strong>
                    {description?.trim() && description.trim() !== label.trim() && renderDescription(description)}
                  </span>
                </label>
              );
            })}
            <label>{en ? "Other" : "その他"}
              <input type="text" value={other} onChange={event => changeOther(event.target.value)}
                onPaste={event => {
                  const text = event.clipboardData.getData("text");
                  if (!/[\r\n]/.test(text)) return;
                  event.preventDefault();
                  const input = event.currentTarget;
                  changeOther(other.slice(0, input.selectionStart ?? 0) + text + other.slice(input.selectionEnd ?? 0));
                }} />
            </label>
          </fieldset>
        );
      })}
      <button type="submit" className="button primary" disabled={!ready}>{t("inbox.textSubmit")}</button>
    </form>
  );
}
