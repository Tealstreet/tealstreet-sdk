# Phemex agent notes

Phemex moves a plain limit's price with one native `/g-orders/replace`, which keeps the order id;
the command reports that id, so a DELEGATED receipt settles applied, not Unknown (TEAL-212). Its
private frame reports the replaced version as `ReplaceToCanceled`/Canceled before the same id
`ReAdded`: that row never ends the order (`OrderRow::replaced_out`). Taken as terminal, it hid live orders.
