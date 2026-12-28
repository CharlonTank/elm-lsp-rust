module Main exposing (main)

import Html
import Page.Tickets
import Ticket


main : Html.Html msg
main =
    Page.Tickets.view [ { title = "One", status = Ticket.Open } ]
