import { useRef, useState } from "react";
import { MicToggle } from "./components/MicToggle";
import { AssistantView } from "./views/AssistantView";
import { SettingsView } from "./views/SettingsView";
import { useMoreBelow } from "./lib/scrollbars";

type View = "assistant" | "settings";

const VIEWS: { id: View; label: string }[] = [
  { id: "assistant", label: "Assistant" },
  { id: "settings", label: "Settings" },
];

export function App() {
  const [view, setView] = useState<View>("assistant");
  const content = useRef<HTMLElement>(null);
  useMoreBelow(content);

  return (
    <div className="app">
      <nav className="tabs" aria-label="Sections">
        <div className="tab-group">
          {VIEWS.map(({ id, label }) => (
            <button
              key={id}
              type="button"
              className="tab"
              aria-current={view === id ? "page" : undefined}
              onClick={() => setView(id)}
            >
              {label}
            </button>
          ))}
        </div>
        <MicToggle />
      </nav>
      <main className="content" ref={content}>
        {view === "assistant" ? <AssistantView /> : <SettingsView />}
      </main>
    </div>
  );
}
