// What the tests' stand-in for client/src/shell.jsx adds for the text actions
// the foot toggles and the shared card frame main.jsx takes from it.
export const shellActions = (React) => ({
  PERSON_ICON: "", SETTINGS_ICON: "", CLOSE_ICON: "",
  BackupWordsButton: ({ onClick }) => React.createElement("button", { onClick }, "Hold for backup"),
  CARD_AMOUNT_SIZE: 36,
  BoxFrame: ({ children }) => React.createElement("div", { "data-card": "" }, children),
  useBox: () => "",
  TextAction: ({ onClick, disabled, children, label, pressed }) => React.createElement("button", { type: "button", onClick, disabled, "aria-label": label, "aria-pressed": pressed }, children),
  PeopleToggles: ({ contacts, back, settingsOn, onContacts, onSettings }) => React.createElement(React.Fragment, null,
    React.createElement("button", { onClick: onContacts, "aria-label": contacts ? back.aria : "Contacts", "aria-pressed": contacts }, contacts ? back.label : "Contacts"),
    React.createElement("button", { onClick: onSettings, "aria-label": settingsOn ? "Close settings" : "Request settings", "aria-pressed": settingsOn }, settingsOn ? "Close" : "Settings")),
});
