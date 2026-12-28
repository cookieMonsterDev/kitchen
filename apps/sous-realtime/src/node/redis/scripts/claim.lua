-- Returns a node that is gone, for the one who clears up after it. ARGV: how many milliseconds nobody
-- else does it.
local time = now()
local claimed = redis.call('ZRANGE', gone, '-inf', time, 'BYSCORE', 'LIMIT', 0, 1)[1]
if claimed then
  redis.call('ZADD', gone, time + ARGV[1], claimed)
end
return claimed or false
