// What the tests' stand-in for client/src/shell.jsx adds for the text actions
// and the shared card frame main.jsx takes from it.
export const shellActions = (React) => ({
  PERSON_ICON: "", SETTINGS_ICON: "", CLOSE_ICON: "",
  BackupWordsButton: ({ onClick }) => React.createElement("button", { onClick }, "Hold for backup"),
  // Marked as the real one is for Escape, unless it removes something.
  FlatClose: ({ label, onClick, disabled, escape = true }) => React.createElement("button", { type: "button", "aria-label": label, onClick, disabled, "data-esc-close": escape ? "" : undefined }),
  useEscapeToClose() {},
  useYieldingTop() {},
  CARD_AMOUNT_SIZE: 36,
  BoxFrame: ({ children }) => React.createElement("div", { "data-card": "" }, children),
  useBox: () => "",
  TextAction: ({ onClick, disabled, children, label, pressed }) => React.createElement("button", { type: "button", onClick, disabled, "aria-label": label, "aria-pressed": pressed }, children),
});
