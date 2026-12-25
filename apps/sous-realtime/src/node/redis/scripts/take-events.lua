-- Takes things about which the backend has to learn something, for a request. Nobody else gets them
-- until they are given back, or until some time has passed. Returns the time, and for each thing its
-- name, 1 or 0, and when a user last had the first status, or nothing.
-- ARGV: the most things, the time and the time until the next look at something that is taken, both in
-- milliseconds.
local time = now()
for _, thing in ipairs(redis.call('ZRANGE', taken, '-inf', time, 'BYSCORE')) do
  -- Whoever took it is gone.
  redis.call('ZREM', taken, thing)
  redis.call('HSET', told, thing, '?')
  redis.call('ZADD', due, time, thing)
end
local found = {}
for _, thing in ipairs(redis.call('ZRANGE', due, '-inf', time, 'BYSCORE', 'LIMIT', 0, ARGV[1])) do
  if redis.call('ZSCORE', taken, thing) then
    redis.call('ZADD', due, time + ARGV[3], thing)
  else
    redis.call('ZREM', due, thing)
    local is_now = is_there(thing) and '1' or '0'
    if is_now ~= (redis.call('HGET', told, thing) or '0') then
      redis.call('ZADD', taken, time + ARGV[2], thing)
      local user = string.match(thing, '^s:(.*)$')
      local last = user and redis.call('HGET', prefix .. ':status:' .. user, 'last')
      found[#found + 1] = { thing, is_now, last or '' }
    end
  end
end
return { time, found }
