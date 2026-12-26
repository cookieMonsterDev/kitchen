-- Says whether the backend has learned about things that were taken. ARGV: 1 or 0 for that, how many
-- milliseconds to wait before it is told again, until when they were taken, then each thing with what
-- was sent, 1 or 0.
for index = 4, #ARGV, 2 do
  local thing, sent = ARGV[index], ARGV[index + 1]
  -- Otherwise somebody else has taken it since then.
  if redis.call('ZSCORE', taken, thing) == ARGV[3] then
    redis.call('ZREM', taken, thing)
    if ARGV[1] == '0' then
      redis.call('HSET', told, thing, '?')
      -- It can be due earlier because it has changed.
      redis.call('ZADD', due, 'NX', now() + ARGV[2], thing)
    elseif sent == '1' then
      redis.call('HSET', told, thing, '1')
    else
      redis.call('HDEL', told, thing)
    end
  end
end
