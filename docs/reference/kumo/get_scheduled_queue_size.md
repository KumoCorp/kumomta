# kumo.get_scheduled_queue_size

```lua
local size = kumo.get_scheduled_queue_size(QUEUE_NAME)
```

{{since('dev')}}

Returns the number of messages in the scheduled queue named `QUEUE_NAME`, or
`nil` if no such scheduled queue currently exists on this node. Calling it
does not create the queue.

`QUEUE_NAME` is a scheduled queue name as described in
[Queues](../queues.md), such as the value returned by
[msg:queue_name()](../message/queue_name.md).

The count is the same value that is reported as `num_scheduled` by
[kcli inspect-sched-q](../kcli/inspect-sched-q.md): messages waiting for a
retry, delayed by throttles, suspensions or a full ready queue, or scheduled
for later. Messages in the ready queue or being delivered are not counted,
so the count is most useful for detecting a backlog that is not draining.

The value is a point-in-time snapshot local to this node; concurrent
receptions may grow the queue slightly past a threshold that you check.

## Example: deferring reception into a deep queue

```lua
local MAX_SCHEDULED = 50000

kumo.on('smtp_server_message_received', function(msg, conn_meta)
  -- Assign tenant, campaign and routing_domain first, as they
  -- determine the queue name
  local queue_name = msg:queue_name()
  local size = kumo.get_scheduled_queue_size(queue_name)
  if size and size >= MAX_SCHEDULED then
    kumo.reject(451, '4.3.2 queue ' .. queue_name .. ' is too deep')
  end
end)
```

Rejecting any one message of a batch in `smtp_server_message_received`
rejects the entire batch.

## Example: deferring before DATA

Checking in [smtp_server_rcpt_to](../events/smtp_server_rcpt_to.md) rejects
just that recipient before `DATA`, so the message content is never
transmitted. There is no message yet, so the policy must build the queue
name itself, and it must match the name that the message will be assigned
later:

* the format is `campaign:tenant@domain`, `campaign:@domain`,
  `tenant@domain` or `domain`, followed by `!routing_domain` if set;
* the domain is lowercased.

In this example the tenant is derived from the envelope sender and stored
in the [connection metadata](../connectionmeta.md), which is copied into
the message metadata on reception, so the message lands in the queue that
was checked:

```lua
local MAX_SCHEDULED = 50000

kumo.on('smtp_server_mail_from', function(sender, conn_meta)
  conn_meta:set_meta('tenant', sender.domain)
end)

kumo.on('smtp_server_rcpt_to', function(recipient, conn_meta)
  local queue_name = string.format(
    '%s@%s',
    conn_meta:get_meta 'tenant',
    recipient.domain:lower()
  )
  local size = kumo.get_scheduled_queue_size(queue_name)
  if size and size >= MAX_SCHEDULED then
    kumo.reject(451, '4.3.2 queue ' .. queue_name .. ' is too deep')
  end
end)
```
