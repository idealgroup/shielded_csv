// One form for both ways in: the address, then a button for each claim
// method. A visitor types the address; a connected wallet fills it in. A
// method that does not claim to the field's address (`own`) needs none.
export function FaucetClaimForm({ actions, value, onChange, busy, children }) {
  const control = "rounded-lg border border-current bg-transparent px-3 py-2";
  return (
    <div className="flex flex-col gap-3 text-sm">
      <label className="flex flex-col gap-2">
        Wallet address or payment request
        <input className={control} value={value} readOnly={!onChange} disabled={busy}
          onChange={onChange && (event => onChange(event.target.value))}
          autoComplete="off" autoCapitalize="none" spellCheck={false} maxLength={2048} />
      </label>
      {children}
      {actions.map(item => <button key={item.id} type="button" className={`${control} disabled:opacity-45`}
        disabled={busy || item.off || (!item.own && !value.trim())} onClick={() => item.onClick?.(value)}>
        {item.label}
      </button>)}
    </div>
  );
}
