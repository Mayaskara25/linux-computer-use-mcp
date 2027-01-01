# Background work and recovery

Use separate lanes only for independent windows. Each lane runs in order. Do not race two clients on the same form or terminal. Use explicit window IDs, keep real pointer input outside lanes and verify each lane's report. On failure, inspect the current state and retry only unfinished actions. A failed batch can have successful side effects.

For an interrupted terminal submission, read the pane before typing. Stop may have left a partial command. Resume does not clear it. If safe and authorized to cancel that line, send only `{"keys":["ctrl+c"]}` to the same pane with its window ID. Ctrl+C can interrupt a running job. Verify the prompt before reissuing anything. Never automatically resume a user stop.

For a browser, check the tab title and URL before editing. Do not start remote debugging on a personal profile. Use a dedicated profile when explicitly requested. For forms, check readback before submitting. An unconfirmed write may have succeeded.
