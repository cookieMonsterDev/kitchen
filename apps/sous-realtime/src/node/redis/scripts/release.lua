-- Lets others clear up after the former selves of a node now. ARGV: these.
for _, node in ipairs(ARGV) do
  redis.call('ZADD', gone, 'XX', 0, node)
end
