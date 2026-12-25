-- Gives up a node, if nobody has done it yet. Others clear up after it when the delay has passed, in
-- milliseconds. Until then its last sign of life is remembered.
local function give_up(node, delay)
  local last = redis.call('ZSCORE', nodes, node)
  if last then
    redis.call('ZREM', nodes, node)
    redis.call('HSET', silent, node, last)
    redis.call('ZADD', gone, now() + delay, node)
  end
end
