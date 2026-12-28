-- What the backend learns through webhooks: whether a thing is there, so whether a node has a part of
-- it. A thing is looked at when it is due, and the backend learns what is different from what it was
-- told last. That is 1 or 0, or ? when nobody knows whether it got it.
local due = prefix .. ':events:due'
local taken = prefix .. ':events:taken'
local told = prefix .. ':events:told'

local function is_there(thing)
  return redis.call('EXISTS', prefix .. ':parts:' .. thing) == 1
end

-- Says that a thing may have changed. It is looked at after the delay, in milliseconds, unless the
-- backend already knows what is true.
local function check(thing, delay)
  local is_now = is_there(thing) and '1' or '0'
  local is_known = is_now == (redis.call('HGET', told, thing) or '0')
  if is_known and not redis.call('ZSCORE', taken, thing) then
    redis.call('ZREM', due, thing)
  else
    redis.call('ZADD', due, now() + delay, thing)
  end
end
