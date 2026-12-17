# spool_in_strategy

{{since('dev')}}

Controls when messages that are loaded from the spool during startup are next
attempted.

The time of the next attempt is not stored in the spool, so it is not known
when kumod starts.

Possible values are:

* `"Immediate"` - the default value. Every message is due immediately. If there
  are many messages with a transient failure then they are all retried right
  after startup, and they will stay close together for later retries.
* `"RetrySchedule"` - the number of attempts and the time of the next retry are
  inferred from the age of the message and the [retry_interval](retry_interval.md)
  and [max_retry_interval](max_retry_interval.md) of the queue.

```lua
kumo.on('get_queue_config', function(domain, tenant, campaign, routing_domain)
  return kumo.make_queue_config {
    retry_interval = '5 minutes',
    max_retry_interval = '1 hour',
    spool_in_strategy = 'RetrySchedule',
  }
end)
```

With the configuration above, a message is retried 5, 15, 35 and 75 minutes
after it was created, and so on. If kumod is restarted when the message is 20
minutes old, then it is next attempted 15 minutes later.

When using `"RetrySchedule"`:

* A message that is younger than `retry_interval` is due immediately, because it
  may not have been attempted yet.
* An older message that was not attempted yet, for example because of a
  [max_message_rate](max_message_rate.md), also waits for its next inferred
  retry. The same applies to a message whose retry was missed while kumod was
  not running. The wait is at most one retry interval.
* If the next inferred retry is past [max_age](max_age.md), or past the `expires`
  set via [msg:set_scheduling](../../message/set_scheduling.md), then the message
  is due immediately.
* A due time set via [msg:set_due](../../message/set_due.md) in the
  [spool_message_enumerated](../../events/spool_message_enumerated.md) event is
  replaced by the next inferred retry.
