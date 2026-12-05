-- Official TechEmpower HTTP/1.1 pipelining script for wrk (depth 16)
init = function(args)
   local depth = tonumber(args[1]) or 16
   local r = {}
   for i = 1, depth do
      r[i] = wrk.format("GET", nil)
   end
   req = table.concat(r)
end

request = function()
   return req
end
