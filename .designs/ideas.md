# Ideas

- huffman encoding during streaming. During encoding the table can be constructed.

Related to planner I see two planners. One where is a resource stored on disk, and where can the resource be loaded in ram. In future I expect that when loading a resource multiple times it will always be loaded to the same ram-space so the encoder can already take advantege of static memory addresses.

Biggest reduction of memory can be achieved by optimizing the charmap.

Interleaving. Currently content on the disk is interleaved to potentially improve read performance where a track switch (head move) can continue reading. During the move head a sector is being skipped. However this interleaving can skip sectors that reduces the amount of accessible data. A more optimal solution would be to be aware of the cyclic ways how sectors are structured. For example a resource could span the first track in order, but on track 2 start from sector 2 till 18 and then fill sector 1. When resource needs track 3 it would then start from sector 3 on track 3 etc. This would move the data more sequential then it currently is stored. The problem so far is that the timing also depends on spinning, encoding etc