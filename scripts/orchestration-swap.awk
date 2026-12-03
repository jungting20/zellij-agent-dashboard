# Count the two top terminals, workers, and the compact bar.
BEGIN {
    for (width = 1; width <= 4; width++) {
        print "pane_template name=\"row" width "\" split_direction=\"vertical\" {"
        for (col = 1; col <= width; col++) print "    pane"
        print "}"
    }
    print "swap_tiled_layout name=\"dashboard-workers\" {"
    for (workers = 0; workers <= 256; workers++) {
        print "    tab exact_panes=" workers + 3 " {"
        print "        row2"
        for (remaining = workers; remaining > 0; remaining -= 4)
            print "        row" (remaining < 4 ? remaining : 4)
        print "        pane size=1 borderless=true { plugin location=\"zellij:compact-bar\"; }"
        print "    }"
    }
    print "}"
}
