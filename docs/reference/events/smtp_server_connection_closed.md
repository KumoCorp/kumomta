# smtp_server_connection_closed

```lua
kumo.on('smtp_server_connection_closed', function(conn_meta, reason) end)
```

{{since('dev')}}

Called by the ESMTP server once per session, after the connection to the
client has closed. The return value is ignored.

The [Connection Metadata](../connectionmeta.md) object is passed as the first
parameter. `reason` is a table with these fields:

* `kind` - one of:
    * `quit` - the client sent `QUIT`
    * `peer_disconnected` - the client closed the connection
    * `timeout` - the client was idle too long
    * `shutdown` - the server is shutting down
    * `load_shed` - rejected before the banner due to memory, disk or spool
      conditions
    * `rejected` - a response that disconnects the client, such as
      `kumo.reject(421, ...)`
    * `tls_failed` - the TLS handshake failed
    * `proxy_failed` - the PROXY protocol header was invalid
    * `error` - an internal error
* `code` - the final SMTP status code sent to the client, or `nil`
* `response` - the final response text sent to the client, or `nil`

```lua
kumo.on('smtp_server_connection_closed', function(conn_meta, reason)
  kumo.log_info(
    'closed',
    conn_meta:get_meta 'received_from',
    reason.kind,
    reason.code
  )
end)
```
