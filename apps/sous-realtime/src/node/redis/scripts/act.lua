-- Changes what goes on in a channel, and tells the nodes with followers. ARGV: channel, node, changes.
if is_known(ARGV[2]) then
  act(ARGV[1], ARGV[2], cjson.decode(ARGV[3]))
end
