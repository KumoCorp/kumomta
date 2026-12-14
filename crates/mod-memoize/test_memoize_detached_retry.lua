local kumo = require 'kumo'

-- Takes longer than the populate_timeout of both caches below.
local function slow()
  kumo.sleep(1.5)
  return 'loaded'
end

-- Both caches are created at file scope, which makes their populate detached:
-- it runs on a background task that populate_timeout can cancel. They are
-- called only from a handler, because a file-scope call would populate
-- inline instead, and populate_timeout cannot cancel an inline populate.
local cached_with_retry = kumo.memoize(slow, {
  name = 'user.detached_retry',
  ttl = '5 minutes',
  capacity = 1,
  populate_timeout = '1s',
  retry_on_populate_timeout = true,
})

local cached_without_retry = kumo.memoize(slow, {
  name = 'user.detached_no_retry',
  ttl = '5 minutes',
  capacity = 1,
  populate_timeout = '1s',
})

kumo.on('main', function()
  local ok, value = pcall(cached_with_retry)
  assert(
    ok and value == 'loaded',
    'expected retry_on_populate_timeout to wait for the slow populate, got '
      .. tostring(value)
  )

  local ok_without = pcall(cached_without_retry)
  assert(
    not ok_without,
    'expected a populate slower than populate_timeout to fail without retry'
  )
  print 'memoize detached retry test OK'
end)
