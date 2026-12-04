// Confirmation is independent of handing a pending coin to its courier.
export function transferProgress(t, receipt) {
  const confirmed = t.confirmation === "confirmed";
  const confirmation = t.confirmation === "l2_confirmed"
    ? "L2 confirmed"
    : t.confirmation === "published" && receipt ? "Preconfirmed" : null;
  const delivery = t.status !== "delivery_failed" ? null
    : t.mailbox_full ? "Receiver Mailbox full on courier service."
    : confirmed && t.handoff_delivered ? "Proof delivery retrying" : "Not delivered, retrying";
  return {
    status: confirmed ? "COMPLETED" : "PENDING",
    memo: [confirmation, delivery].filter(Boolean).join(" · ")
      || (confirmed && t.status === "confirmed" && !t.courier && t.direction === "sent"
        ? "Share the handoff" : null),
  };
}
