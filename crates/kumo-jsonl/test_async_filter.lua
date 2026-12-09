local kumo = require 'kumo'

-- Tailer filter functions must be able to call async functions. The filter
-- runs while the tailer is being polled from inside the batches() iterator,
-- and a filter that yields there used to fail with "attempt to yield across
-- a C-call boundary".

local is_delivery = kumo.memoize(function(t)
  kumo.time.sleep(0.01)
  return t == 'Delivery'
end, { name = 'user.jsonl_async_filter', ttl = '1 minute', capacity = 10 })

local function make_log_dir()
  local dir = os.tmpname()
  os.remove(dir)
  local w <close> = kumo.jsonl.new_writer { log_dir = dir }
  w:write_record { type = 'Delivery', id = 1 }
  w:write_record { type = 'Bounce', id = 2 }
  w:write_record { type = 'Delivery', id = 3 }
  return dir
end

local function remove_log_dir(dir)
  for _, path in ipairs(kumo.fs.read_dir(dir)) do
    os.remove(path)
  end
  os.remove(dir)
end

local function test_single_consumer()
  local dir = make_log_dir()
  local tailer <close> = kumo.jsonl.new_tailer(
    { directory = dir, max_batch_latency = '100ms' },
    function(record)
      return is_delivery(record.type)
    end
  )

  local ids = {}
  for batch in tailer:batches() do
    for record in batch:iter_records() do
      table.insert(ids, record.id)
    end
    if #ids >= 2 then
      break
    end
  end
  remove_log_dir(dir)

  assert(#ids == 2, 'expected 2 records, got ' .. #ids)
  assert(ids[1] == 1, 'first should be id 1, got ' .. tostring(ids[1]))
  assert(ids[2] == 3, 'second should be id 3, got ' .. tostring(ids[2]))
end

local function test_multi_consumer()
  local dir = make_log_dir()
  local tailer <close> = kumo.jsonl.new_multi_tailer {
    directory = dir,
    consumers = {
      {
        name = 'deliveries',
        max_batch_latency = '100ms',
        filter = function(record)
          return is_delivery(record.type)
        end,
      },
      {
        name = 'bounces',
        max_batch_latency = '100ms',
        filter = function(record)
          kumo.time.sleep(0.01)
          return record.type == 'Bounce'
        end,
      },
    },
  }

  local ids = { deliveries = {}, bounces = {} }
  for batches in tailer:batches() do
    for _, batch in ipairs(batches) do
      for record in batch:iter_records() do
        table.insert(ids[batch:consumer_name()], record.id)
      end
    end
    if #ids.deliveries >= 2 and #ids.bounces >= 1 then
      break
    end
  end
  remove_log_dir(dir)

  assert(
    #ids.deliveries == 2 and ids.deliveries[1] == 1 and ids.deliveries[2] == 3,
    'unexpected deliveries: ' .. kumo.json_encode(ids.deliveries)
  )
  assert(
    #ids.bounces == 1 and ids.bounces[1] == 2,
    'unexpected bounces: ' .. kumo.json_encode(ids.bounces)
  )
end

kumo.on('main', function()
  test_single_consumer()
  test_multi_consumer()
end)
