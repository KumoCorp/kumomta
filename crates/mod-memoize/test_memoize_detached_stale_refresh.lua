local kumo = require 'kumo'

local function compute()
  return math.random(1, 1000000000)
end

-- A detached cache with stale reads: after expiry, a lookup starts a background
-- refresh, which must eventually replace the expired value. The cache is called
-- only from a handler: a file-scope call runs inline during the config's policy
-- load and would refresh the entry before the detached task does, which would
-- let this test pass even if the detached refresh were broken.
local cached = kumo.memoize(compute, {
  name = 'user.detached_stale_refresh',
  ttl = '1s',
  capacity = 1,
  populate_timeout = '5s',
  allow_stale_reads = true,
})

kumo.on('main', function()
  local first = cached()
  kumo.sleep(1.5)

  local refreshed = nil
  for _ = 1, 40 do
    local v = cached()
    if v ~= first then
      refreshed = v
      break
    end
    kumo.sleep(0.1)
  end
  assert(
    refreshed ~= nil,
    'expected the background refresh to replace the expired value'
  )
  print 'memoize detached stale refresh test OK'
end)
